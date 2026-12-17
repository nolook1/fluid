// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask <command>`: build, run, test and debug fluid.
//!
//! Host tool, standard library only. Commands:
//!
//! * `build [--release]`  build the loader and substrate and lay out an EFI
//!   system partition under `target/esp/<profile>/`
//! * `run [--release] [--window]` boot in QEMU with the serial console on
//!   stdio (`--window`: also a display window, for the desktop)
//! * `gdb [--release]`    boot in QEMU paused, with a GDB stub on :1234,
//!   and start GDB with the substrate's symbols (`--check`: non-interactive
//!   smoke test that a breakpoint in the substrate is hit)
//! * `test`               host unit tests, then boot the in-kernel test
//!   suite and the panic-path test in QEMU
//! * `bugreport`          Phase 9: a bug captured on one QEMU CPU model
//!   reproduces on another from its report tuple
//! * `cache`              Phase 9: the native-code cache, signed by a TPM
//!   (swtpm) and by the fallback key, with a tampered entry; 0.1.1: a load
//!   that times out
//! * `recovery`           0.1.1: quarantine across clients, bug reports,
//!   outbox overflow and a fault in the sandbox host, each injected
//! * `desktop`            Phase 10 and stages D1-D2: the desktop through its
//!   launcher and input devices, closing and reopening an app, the hostile
//!   test app's attempts refused, RAM in use and idle wakeups
//! * `repro`              build twice from different directories and check
//!   the artifacts are bit-for-bit identical
//! * `size`               count substrate code against its budget (spec §11)
//! * `verify`             run the Kani model checks in `substrate-core`,
//!   `sandbox-core`, `supervisor-core` and `ecs`
//! * `access`             a test-only screen reader saves and opens a file
//!   in Notes through the picker, by the accessibility service alone
//! * `ci`                 everything CI runs: fmt, clippy, size, test, gdb
//!   check, repro (Kani runs as a separate CI job)
//!
//! Environment overrides: `QEMU`, `OVMF_CODE`, `OVMF_VARS`.

mod disk;

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const KERNEL_TARGET: &str = "x86_64-unknown-none";
const LOADER_TARGET: &str = "x86_64-unknown-uefi";
/// QEMU exit statuses produced by the substrate's `qemu::exit`.
const QEMU_SUCCESS: i32 = 33;
const QEMU_FAILURE: i32 = 35;
/// The display size QEMU reports to the compositor before any window
/// resize (virtio-vga's `xres`, `yres`): the size the tests' pointer
/// coordinates are in.
/// The screen QEMU starts with in tests (the tests' coordinates assume
/// it), and in `run`, where the desktop then follows QEMU's window.
const DISPLAY: (u32, u32) = (1024, 768);
const RUN_DISPLAY: (u32, u32) = (1280, 800);
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);

type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let release = args.iter().any(|a| a == "--release");
    let result = match args.first().map(String::as_str) {
        Some("build") => build(&Build::new(release, &[])).map(|_| ()),
        Some("run") => {
            // The desktop is for using: it runs optimised unless asked
            // (`--debug`); a debug build draws about twice as slowly.
            let window = args.iter().any(|a| a == "--window");
            run(release || window && !args.iter().any(|a| a == "--debug"), window)
        }
        Some("gdb") => gdb(release, args.iter().any(|a| a == "--check")),
        Some("test") => test(),
        Some("cells") => cells_test(),
        Some("undo") => undo_test(),
        Some("sandbox") => sandbox_test(),
        Some("placement") => placement_test(),
        Some("reclaim") => reclaim_test(),
        Some("fused") => fused_test(),
        Some("keys") => keys_test(),
        Some("bugreport") => bugreport_test(),
        Some("cache") => cache_test(),
        Some("desktop") => desktop_test(),
        Some("apps") => apps_test(),
        Some("access") => access_test(),
        Some("workflow") => workflow_test(),
        Some("restart") => restart_test(),
        Some("audio") => audio_test(),
        Some("recovery") => recovery_test(),
        Some("repro") => repro(),
        Some("ci") => ci(),
        Some("size") => size(),
        Some("verify") => verify(),
        _ => {
            eprintln!(
                "usage: cargo xtask <build|run|gdb|test|cells|sandbox|placement|undo|reclaim|fused|keys|bugreport|cache|desktop|apps|access|workflow|restart|audio|recovery|repro|size|verify|ci> [--release] [--check] [--window]"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// One configuration of the bootable image.
struct Build {
    release: bool,
    features: Vec<String>,
    /// Cells the supervisor places on the sandbox rung (comma-separated).
    sandbox: &'static str,
    /// Fused groups, `client>server` pairs (`FLUID_FUSE`).
    fuse: &'static str,
    /// The placement policy cell may move cells at run time (otherwise
    /// they stay where they start).
    policy: bool,
    /// Cells built from third-party code (comma-separated): never placed
    /// in a shared address space.
    third_party: &'static str,
    /// Pinned lowering (Phase 9): the CPU and optimisation profiles of a
    /// bug report (`FLUID_LOWER_CPU`, `FLUID_LOWER_OPT`); empty: this
    /// machine's own.
    lower_cpu: String,
    lower_opt: String,
    /// Workspace to build from (differs from `root()` in `repro`).
    workspace: PathBuf,
    target_dir: PathBuf,
}

impl Build {
    fn new(release: bool, features: &[&str]) -> Build {
        let workspace = root();
        Build {
            release,
            features: features.iter().map(|s| s.to_string()).collect(),
            sandbox: "",
            fuse: "",
            policy: true,
            third_party: "",
            lower_cpu: env::var("FLUID_LOWER_CPU").unwrap_or_default(),
            lower_opt: env::var("FLUID_LOWER_OPT").unwrap_or_default(),
            target_dir: workspace.join("target"),
            workspace,
        }
    }

    fn profile(&self) -> &'static str {
        if self.release { "release" } else { "debug" }
    }

    /// Name of the ESP directory, unique per profile and feature set.
    fn esp_name(&self) -> String {
        let mut n = self.profile().to_string();
        for f in &self.features {
            n.push('-');
            n.push_str(&f.replace('/', "_"));
        }
        if !self.sandbox.is_empty() {
            n.push_str("-sandbox");
        }
        if !self.fuse.is_empty() {
            n.push_str("-fused");
        }
        if !self.policy {
            n.push_str("-fixed");
        }
        if !self.third_party.is_empty() {
            n.push_str("-third-party");
        }
        if !self.lower_cpu.is_empty() || !self.lower_opt.is_empty() {
            n.push_str("-pinned");
        }
        n
    }

    fn kernel_elf(&self) -> PathBuf {
        self.target_dir.join(KERNEL_TARGET).join(self.profile()).join("substrate")
    }

    fn loader_efi(&self) -> PathBuf {
        self.target_dir.join(LOADER_TARGET).join(self.profile()).join("fluid-loader.efi")
    }
}

/// Builds both binaries and returns the ESP directory.
fn build(b: &Build) -> Result<PathBuf> {
    // Feature builds share target dirs with the plain build; cargo keeps
    // them apart by fingerprint, but the output file name is the same, so
    // the ESP is assembled right after each build.
    let remap = format!("--remap-path-prefix={}=/fluid", b.workspace.display());

    // User programs first: linked low, without the kernel code model, in
    // their own target directory so their flags never invalidate the
    // substrate's build.
    // The cells come first, because init embeds them.
    let user_dir = b.target_dir.join("user");
    let user_out = user_dir.join(KERNEL_TARGET).join(b.profile());
    let ir_out = build_ir(b)?;
    let apps_out = build_apps(b)?;
    let compiler = compiler_digest(b)?;
    for pkg in ["cells", "init"] {
        let mut cmd = cargo();
        cmd.current_dir(&b.workspace)
            .args(["build", "--package", pkg, "--bins", "--target", KERNEL_TARGET])
            .arg("--target-dir")
            .arg(&user_dir)
            .env("FLUID_CELLS_DIR", &user_out)
            .env("FLUID_IR_DIR", &ir_out)
            .env("FLUID_APPS_DIR", &apps_out)
            .env("FLUID_SANDBOX", b.sandbox)
            .env("FLUID_FUSE", b.fuse)
            .env("FLUID_PLACEMENT", if b.policy { "policy" } else { "fixed" })
            .env("FLUID_THIRD_PARTY", b.third_party)
            .env("FLUID_COMPILER_DIGEST", &compiler)
            .env("FLUID_LOWER_CPU", &b.lower_cpu)
            .env("FLUID_LOWER_OPT", &b.lower_opt);
        cmd.args(package_features(b, pkg));
        // Cells are embedded in init, so their debug information would be
        // loaded into memory: strip it.
        let strip = if pkg == "cells" { "-Cstrip=debuginfo" } else { "-Cstrip=none" };
        cmd.env("CARGO_ENCODED_RUSTFLAGS", ["-Crelocation-model=static", strip, &remap].join("\x1f"));
        if b.release {
            cmd.arg("--release");
        }
        status(&mut cmd, &format!("build {pkg}"))?;
    }
    let init_elf = user_out.join("init");

    for (pkg, target, features) in [
        ("loader", LOADER_TARGET, String::new()),
        (
            "substrate",
            KERNEL_TARGET,
            b.features.iter().filter(|f| !f.contains('/')).cloned().collect::<Vec<_>>().join(","),
        ),
    ] {
        let mut cmd = cargo();
        cmd.current_dir(&b.workspace)
            .args(["build", "--package", pkg, "--target", target])
            .arg("--target-dir")
            .arg(&b.target_dir)
            .env("FLUID_INIT_ELF", &init_elf)
            // Appended to the rustflags in .cargo/config.toml.
            .arg("--config")
            .arg(format!("target.{target}.rustflags=[\"{remap}\"]"));
        if b.release {
            cmd.arg("--release");
        }
        if !features.is_empty() {
            cmd.args(["--features", &features]);
        }
        status(&mut cmd, &format!("build {pkg}"))?;
    }
    let esp = b.target_dir.join("esp").join(b.esp_name());
    let boot = esp.join("EFI").join("BOOT");
    let fluid = esp.join("fluid");
    fs::create_dir_all(&boot).map_err(|e| format!("create {}: {e}", boot.display()))?;
    fs::create_dir_all(&fluid).map_err(|e| format!("create {}: {e}", fluid.display()))?;
    copy(&b.loader_efi(), &boot.join("BOOTX64.EFI"))?;
    copy(&b.kernel_elf(), &fluid.join("substrate.elf"))?;
    Ok(esp)
}

/// The JSON target of app cells built with std (`std-fluid/`).
const APP_TARGET: &str = "fluid-app";

/// fluid's std: the pinned toolchain's library sources with
/// `std-fluid/std.patch` applied (the platform layer for app cells),
/// under `$CARGO_HOME/fluid-std/<hash>/library`. Prepared once per patch and
/// toolchain.
fn std_sources(b: &Build) -> Result<PathBuf> {
    let sysroot = Command::new(env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
        .current_dir(&b.workspace)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| format!("rustc --print sysroot: {e}"))?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim());
    let src = sysroot.join("lib/rustlib/src/rust/library");
    if !src.join("std").exists() {
        return Err(format!("{} missing: the toolchain needs its rust-src component", src.display()));
    }
    let patch_file = b.workspace.join("std-fluid/std.patch");
    let patch = read(&patch_file)?;
    let mut key = patch.clone();
    key.extend_from_slice(cargo_rustc_version(&b.workspace)?.as_bytes());
    // In cargo's home, not the workspace: cargo hashes the absolute path
    // of std's sources into every crate it builds, so one place for every
    // checkout keeps the app binaries the same wherever the workspace is.
    let dir = cargo_home().join("fluid-std").join(&sha256::hex(&key)[..16]);
    let lib = dir.join("library");
    if dir.join("ready").exists() {
        return Ok(lib);
    }
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut cp = Command::new("cp");
    cp.arg("-R").arg(&src).arg(&lib);
    status(&mut cp, "copy the library sources")?;
    let mut patch = Command::new("patch");
    patch.args(["-p1", "--quiet", "--forward", "-d"]).arg(&lib).arg("-i").arg(&patch_file);
    status(&mut patch, "apply std-fluid/std.patch")?;
    fs::write(dir.join("ready"), b"").map_err(|e| e.to_string())?;
    Ok(lib)
}

/// Builds the app cells (`crates/apps`): std for fluid from
/// [`std_sources`], egui, and the apps, for `std-fluid/fluid-app.json`
/// (x86-64 with SSE2; the substrate saves those registers for cells
/// whose manifest says `fpu=yes`). Returns the directory holding them.
fn build_apps(b: &Build) -> Result<PathBuf> {
    let dir = b.target_dir.join("apps");
    let mut cmd = apps_cargo(b, "build")?;
    // `profile.app` in Cargo.toml: optimised for size, one LTO unit.
    let profile = if b.release { "app" } else { "debug" };
    if b.release {
        cmd.args(["--profile", "app"]);
    }
    status(&mut cmd, "build the app cells")?;
    Ok(dir.join(APP_TARGET).join(profile))
}

/// `cargo SUB` for the app cells, with fluid's std (`build` or `clippy`).
fn apps_cargo(b: &Build, sub: &str) -> Result<Command> {
    let lib = std_sources(b)?;
    let dir = b.target_dir.join("apps");
    let mut cmd = cargo();
    cmd.current_dir(&b.workspace)
        .args([sub, "--package", "apps", "--bins"])
        .args(["-Zbuild-std=std,panic_abort", "-Zbuild-std-features=compiler-builtins-mem", "-Zjson-target-spec"])
        // By name, found through RUST_TARGET_PATH: given as a path, the
        // target's absolute path goes into every crate's hash, and the
        // binaries depend on where the workspace is.
        .args(["--target", APP_TARGET])
        .env("RUST_TARGET_PATH", b.workspace.join("std-fluid"))
        .arg("--target-dir")
        .arg(&dir)
        // Cargo's build-std reads the library from the sysroot unless
        // told otherwise; this is how it builds fluid's std instead.
        .env("__CARGO_TESTS_ONLY_SRC_ROOT", &lib)
        // build-std is unstable; the toolchain stays the pinned stable one.
        .env("RUSTC_BOOTSTRAP", "1");
    cmd.args(package_features(b, "apps"));
    // std's sources sit under the target directory, which cargo names
    // relative to the workspace when it is inside it: remap that form too,
    // or the binaries depend on where the target directory is.
    // std's sources first: they are inside cargo's home, and the last
    // matching prefix wins.
    let std_dir = lib.parent().unwrap_or(&lib);
    let remap = [
        format!("--remap-path-prefix={}=/fluid", b.workspace.display()),
        format!("--remap-path-prefix={}=/cargo", cargo_home().display()),
        format!("--remap-path-prefix={}=/rustc", std_dir.display()),
    ];
    // A target found by name in RUST_TARGET_PATH is unstable for rustc.
    let flags =
        ["-Cstrip=debuginfo".to_string(), "-Zunstable-options".into()].into_iter().chain(remap).collect::<Vec<_>>();
    cmd.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    Ok(cmd)
}

/// Cargo's home (where crates.io sources are unpacked).
fn cargo_home() -> PathBuf {
    env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".cargo"))
}

/// Cells that are also built to IR for the sandbox rung.
const IR_CELLS: [&str; 7] = ["console", "kv", "ping", "pinger", "shell", "ramdisk", "store"];

/// Builds the rustc backend, then the IR cells through it; returns the
/// directory holding the IR modules. The backend needs its own pinned
/// nightly (`codegen/rust-toolchain.toml`), so both go through the rustup
/// proxy with the workspace toolchain's variables removed.
fn build_ir(b: &Build) -> Result<PathBuf> {
    let codegen = b.workspace.join("codegen");
    let pinned = fs::read_to_string(codegen.join("rust-toolchain.toml")).map_err(|e| e.to_string())?;
    let toolchain = pinned
        .lines()
        .find_map(|l| l.strip_prefix("channel = \""))
        .and_then(|l| l.strip_suffix('"'))
        .ok_or("no channel in codegen/rust-toolchain.toml")?;
    let clean = |cmd: &mut Command| {
        for v in ["RUSTUP_TOOLCHAIN", "RUSTC", "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_TARGET_DIR"] {
            cmd.env_remove(v);
        }
    };
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&codegen).args(["build", "--release", "--quiet"]);
    clean(&mut cmd);
    status(&mut cmd, "build the rustc backend")?;
    // Cargo does not notice a changed backend, so it is used under a name
    // derived from its contents (outside the target directory, so that
    // builds from two directories pass the same flags; see `repro`).
    // `.so` on Linux, `.dylib` on macOS.
    let (prefix, suffix) = (env::consts::DLL_PREFIX, env::consts::DLL_SUFFIX);
    let so = read(&codegen.join(format!("target/release/{prefix}rustc_codegen_cellir{suffix}")))?;
    let hash = &sha256::hex(&so)[..16];
    let backend = env::temp_dir().join(format!("fluid-backend-{hash}{suffix}"));
    if !backend.exists() {
        let tmp = backend.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, &so).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &backend).map_err(|e| e.to_string())?;
    }
    let sysroot = Command::new("rustc")
        .arg(format!("+{toolchain}"))
        .args(["--print", "sysroot"])
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        .output()
        .map_err(|e| format!("rustc --print sysroot: {e}"))?;
    let sysroot = String::from_utf8_lossy(&sysroot.stdout).trim().to_string();
    let flags = [
        format!("-Zcodegen-backend={}", backend.display()),
        format!("--remap-path-prefix={}=/fluid", b.workspace.display()),
        format!("--remap-path-prefix={sysroot}/lib/rustlib/src/rust=/rustc"),
    ];
    let ir_dir = b.target_dir.join("ir");
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&b.workspace)
        .arg(format!("+{toolchain}"))
        .args(["build", "--release", "--quiet", "--package", "cells"])
        .args(IR_CELLS.iter().flat_map(|c| ["--bin", c]))
        .args(package_features(b, "cells"))
        .args(["-Zbuild-std=core", "-Zjson-target-spec", "--target"])
        .arg(codegen.join("targets/fluid-cell.json"))
        .arg("--target-dir")
        .arg(&ir_dir);
    clean(&mut cmd);
    cmd.env("CARGO_ENCODED_RUSTFLAGS", flags.join("\x1f"));
    status(&mut cmd, "build the IR cells")?;
    Ok(ir_dir.join("fluid-cell").join("release"))
}

/// The IR compiler's digest for bug reports (Phase 9): SHA-256 over its
/// sources, the features init builds it with, and the toolchain that
/// compiles it, the first 16 bytes in hex. Two builds with the same
/// digest lower the same IR the same way.
fn compiler_digest(b: &Build) -> Result<String> {
    let dir = b.workspace.join("crates").join("cellir");
    let mut files = vec![PathBuf::from("Cargo.toml")];
    let mut stack = vec![PathBuf::from("src")];
    while let Some(d) = stack.pop() {
        let entries = fs::read_dir(dir.join(&d)).map_err(|e| format!("read {}: {e}", d.display()))?;
        for e in entries {
            let e = e.map_err(|e| e.to_string())?;
            let rel = d.join(e.file_name());
            if e.file_type().map_err(|e| e.to_string())?.is_dir() { stack.push(rel) } else { files.push(rel) }
        }
    }
    files.sort();
    let mut all = Vec::new();
    for f in &files {
        let data = read(&dir.join(f))?;
        all.extend_from_slice(f.to_string_lossy().as_bytes());
        all.extend_from_slice(&(data.len() as u64).to_le_bytes());
        all.extend_from_slice(&data);
    }
    let mut features: Vec<&str> = b.features.iter().filter_map(|f| f.strip_prefix("init/")).collect();
    features.sort();
    all.extend_from_slice(features.join(",").as_bytes());
    let rustc = cargo_rustc_version(&b.workspace)?;
    all.extend_from_slice(rustc.as_bytes());
    Ok(sha256::hex(&all)[..32].to_string())
}

/// `rustc -vV` of the toolchain the workspace builds with.
fn cargo_rustc_version(ws: &Path) -> Result<String> {
    let out = Command::new(env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
        .current_dir(ws)
        .arg("-vV")
        .output()
        .map_err(|e| format!("rustc -vV: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `--features` for a package, from the build's `<package>/…` features.
fn package_features(b: &Build, pkg: &str) -> Vec<String> {
    let prefix = format!("{pkg}/");
    let f: Vec<&str> = b.features.iter().filter_map(|f| f.strip_prefix(prefix.as_str())).collect();
    if f.is_empty() { vec![] } else { vec!["--features".into(), f.join(",")] }
}

fn cargo() -> Command {
    Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

fn copy(from: &Path, to: &Path) -> Result {
    fs::copy(from, to).map(|_| ()).map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))
}

fn status(cmd: &mut Command, what: &str) -> Result {
    let s = cmd.status().map_err(|e| format!("{what}: {e}"))?;
    if s.success() { Ok(()) } else { Err(format!("{what} failed ({s})")) }
}

fn ovmf() -> Result<(PathBuf, PathBuf)> {
    // Debian/Ubuntu's OVMF package, then the EDK2 build QEMU itself ships
    // (MacPorts, Homebrew on Intel and Apple silicon, other Linux).
    let known = [
        ("/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_VARS_4M.fd"),
        ("/opt/local/share/qemu/edk2-x86_64-code.fd", "/opt/local/share/qemu/edk2-i386-vars.fd"),
        ("/usr/local/share/qemu/edk2-x86_64-code.fd", "/usr/local/share/qemu/edk2-i386-vars.fd"),
        ("/opt/homebrew/share/qemu/edk2-x86_64-code.fd", "/opt/homebrew/share/qemu/edk2-i386-vars.fd"),
        ("/usr/share/qemu/edk2-x86_64-code.fd", "/usr/share/qemu/edk2-i386-vars.fd"),
    ];
    let (code0, vars0) =
        known.iter().find(|(c, v)| Path::new(c).exists() && Path::new(v).exists()).unwrap_or(&known[0]);
    let code = env::var("OVMF_CODE").unwrap_or_else(|_| code0.to_string());
    let vars = env::var("OVMF_VARS").unwrap_or_else(|_| vars0.to_string());
    for p in [&code, &vars] {
        if !Path::new(p).exists() {
            return Err(format!("UEFI firmware not found at {p}; install OVMF or set OVMF_CODE/OVMF_VARS"));
        }
    }
    Ok((code.into(), vars.into()))
}

/// The QEMU command line shared by every mode. The machine is pinned
/// (q35, qemu64 CPU, 256 MiB, one CPU) so runs are comparable.
/// Run QEMU with `-icount` (see [`qemu`]).
static ICOUNT: AtomicBool = AtomicBool::new(false);
/// Give the emulated CPU protection keys (the memory-key rung). Off by
/// default, like the first real target (a Kaby Lake MacBook Pro).
static PKU: AtomicBool = AtomicBool::new(false);
/// A QEMU CPU model instead of the default (the bug-report test's second
/// machine).
static CPU: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// A software TPM's control socket (swtpm), attached as a TPM 2.0 TIS
/// device.
static TPM: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// QEMU's audio backend for the virtio-sound device: `none` (sound is
/// played and dropped), `wav,...` in the audio test, the host's own in
/// `run`.
static AUDIODEV: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Whether this QEMU has virtio-sound (8.2 and later); without it the
/// sound cell has no device and `beep` says so.
fn has_virtio_sound() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        Command::new(env::var("QEMU").unwrap_or_else(|_| "qemu-system-x86_64".into()))
            .args(["-device", "help"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("\"virtio-sound-pci\""))
            .unwrap_or(false)
    })
}

fn qemu(esp: &Path, debug_exit: bool) -> Result<Command> {
    let (code, vars) = ovmf()?;
    // The firmware writes to its variable store, so each ESP gets a copy.
    let vars_copy = esp.with_extension("vars.fd");
    copy(&vars, &vars_copy)?;
    let mut cmd = Command::new(env::var("QEMU").unwrap_or_else(|_| "qemu-system-x86_64".into()));
    let model = CPU.lock().unwrap().clone();
    let cpu = match model {
        Some(m) => m,
        None if PKU.load(Ordering::Relaxed) => "qemu64,+nx,+pku".into(),
        None => "qemu64,+nx".into(),
    };
    cmd.args(["-machine", "q35", "-cpu", &cpu, "-m", "256M", "-smp", "1"])
        .args(["-display", "none", "-no-reboot", "-net", "none"])
        // One time-stamp tick per guest instruction: measurements become
        // exact instruction counts, the same on every run and machine.
        .args(if ICOUNT.load(Ordering::Relaxed) { &["-icount", "shift=0"][..] } else { &[][..] })
        // VT-d, so driver cells' DMA is confined. Interrupt remapping is not
        // used yet.
        .args(["-device", "intel-iommu,intremap=off"])
        .arg("-drive")
        .arg(format!("if=pflash,format=raw,readonly=on,file={}", code.display()))
        .arg("-drive")
        .arg(format!("if=pflash,format=raw,file={}", vars_copy.display()))
        .arg("-drive")
        .arg(format!("format=raw,file=fat:rw:{}", esp.display()));
    if debug_exit {
        cmd.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    }
    if let Some(sock) = TPM.lock().unwrap().as_ref() {
        cmd.arg("-chardev").arg(format!("socket,id=chrtpm,path={}", sock.display())).args([
            "-tpmdev",
            "emulator,id=tpm0,chardev=chrtpm",
            "-device",
            "tpm-tis,tpmdev=tpm0",
        ]);
    }
    Ok(cmd)
}

/// Attaches a raw disk image as a virtio 1.x block device whose DMA goes
/// through the IOMMU (`iommu_platform`), which is what the virtio-blk
/// cell drives.
fn attach_devices(cmd: &mut Command, image: &Path, display: (u32, u32)) {
    // A virtio GPU with a VGA-compatible framebuffer (virtio-vga) for the
    // compositor cell, instead of the default VGA: the framebuffer and
    // mode registers are the Bochs display's, and the virtio side reports
    // the size of the window QEMU shows it in (0.3.0).
    cmd.args([
        "-vga",
        "none",
        "-device",
        &format!("virtio-vga,xres={},yres={},disable-legacy=on,iommu_platform=on", display.0, display.1),
    ]);
    // A keyboard and a tablet (absolute pointer) for the desktop, virtio
    // 1.x behind the IOMMU like the other devices, with MSI-X.
    for dev in ["virtio-keyboard-pci", "virtio-tablet-pci"] {
        cmd.args(["-device", &format!("{dev},disable-legacy=on,iommu_platform=on")]);
    }
    // A network card on QEMU's user-mode network (no host setup).
    cmd.args(["-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0,disable-legacy=on,iommu_platform=on"]);
    cmd.arg("-drive")
        .arg(format!("file={},if=none,id=d0,format=raw", image.display()))
        .args(["-device", "virtio-blk-pci,drive=d0,disable-legacy=on,iommu_platform=on"]);
    // A sound card, behind the IOMMU like the others.
    if has_virtio_sound() {
        let backend = AUDIODEV.lock().unwrap().clone().unwrap_or_else(|| "none".into());
        cmd.arg("-audiodev")
            .arg(format!("{backend},id=snd0"))
            .args(["-device", "virtio-sound-pci,audiodev=snd0,disable-legacy=on,iommu_platform=on"]);
    }
}

const WELCOME: &[u8] = b"Welcome to fluid. Every program you talk to here is a cell in its own address space.\n";

fn run(release: bool, window: bool) -> Result {
    let esp = build(&Build::new(release, &[]))?;
    let image = root().join("target").join("disk.img");
    if !image.exists() {
        disk::create(&image, &[("readme.txt", WELCOME)])?;
        eprintln!("xtask: created {}", image.display());
    }
    eprintln!("xtask: booting; quit with Ctrl-A X");
    let mut cmd = qemu(&esp, false)?;
    cmd.args(["-serial", "mon:stdio"]);
    if window {
        // A window for the display, keyboard and tablet (the last
        // `-display` wins); type `desktop` in the shell to start it.
        cmd.args(["-display", "default"]);
    }
    // Sound through the host (`beep` in the shell).
    let host = if cfg!(target_os = "macos") { "coreaudio" } else { "pa" };
    *AUDIODEV.lock().unwrap() = Some(env::var("FLUID_AUDIODEV").unwrap_or_else(|_| host.into()));
    attach_devices(&mut cmd, &image, RUN_DISPLAY);
    status(&mut cmd, "qemu")
}

/// Takes a screenshot once the output contains `after`.
struct Screenshot<'a> {
    after: &'a str,
    file: PathBuf,
}

/// Boots with a disk, types `lines` into the shell (each after the next
/// prompt), and returns the exit status and everything printed.
/// Prompts in the shell's output. The console driver writes the prompt
/// byte by byte, so a log line from the supervisor (which runs at a higher
/// priority and prints each line at once) can land in the middle of it;
/// such lines are left out before counting.
fn prompts(out: &str) -> usize {
    // The sandbox host and client stubs log too, and their lines can land
    // between a prompt and its trailing space.
    strip_lines(out, &["supervisor: ", "placement: ", "sandbox: ", "rt: "]).matches("fluid> ").count()
}

/// The output with the supervisor's and the policy's log lines taken out,
/// even where one landed in the middle of a line the console driver was
/// writing byte by byte.
fn without_logs(out: &str) -> String {
    strip_lines(out, &["supervisor: ", "placement: "])
}

/// `out` with every line that starts at one of `prefixes` cut out, to its
/// newline, wherever it starts.
fn strip_lines(out: &str, prefixes: &[&str]) -> String {
    let mut clean = String::with_capacity(out.len());
    let mut rest = out;
    while let Some(i) = prefixes.iter().filter_map(|p| rest.find(p)).min() {
        clean.push_str(&rest[..i]);
        rest = match rest[i..].find('\n') {
            Some(j) => &rest[i + j + 1..],
            None => "",
        };
    }
    clean.push_str(rest);
    clean
}

fn shell_session(
    esp: &Path,
    image: &Path,
    lines: &[&str],
    shot: Option<&Screenshot>,
    allow_crashes: bool,
) -> Result<(i32, String)> {
    let mut cmd = qemu(esp, true)?;
    // Unix socket paths must be under 108 bytes, which a CI checkout's
    // ESP path is not: name it after a hash of that path in /tmp.
    let tag = &sha256::hex(esp.to_string_lossy().as_bytes())[..16];
    let monitor = env::temp_dir().join(format!("fluid-{tag}.monitor.sock"));
    let qmp = env::temp_dir().join(format!("fluid-{tag}.qmp.sock"));
    let vnc = env::temp_dir().join(format!("fluid-{tag}.vnc.sock"));
    let _ = fs::remove_file(&monitor);
    let _ = fs::remove_file(&qmp);
    let _ = fs::remove_file(&vnc);
    // A VNC server too, only so that `@resize` can ask for another window
    // size the way a VNC viewer does (SetDesktopSize).
    cmd.arg("-vnc").arg(format!("unix:{}", vnc.display()));
    cmd.args(["-serial", "stdio", "-monitor"])
        .arg(format!("unix:{},server=on,wait=off", monitor.display()))
        .arg("-qmp")
        .arg(format!("unix:{},server=on,wait=off", qmp.display()))
        .stdout(Stdio::piped())
        .stdin(Stdio::piped());
    attach_devices(&mut cmd, image, DISPLAY);
    let mut shot_taken = shot.is_none();
    let mut child = cmd.spawn().map_err(|e| format!("qemu: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut out = String::new();
    let mut printed = 0;
    let mut sent = 0;
    let mut typed = 0;
    let mut waited = 0;
    // The guest's screen, for `@point`; and the VNC connection that
    // asked for it, kept open.
    let mut screen = DISPLAY;
    let mut viewer = None;
    let start = Instant::now();
    let code = loop {
        while let Ok(chunk) = rx.try_recv() {
            out.push_str(&strip_ansi(&String::from_utf8_lossy(&chunk).replace('\r', "")));
        }
        if let Some(i) = out[printed..].rfind('\n') {
            for l in out[printed..printed + i + 1].lines() {
                println!("  | {l}");
            }
            printed += i + 1;
        }
        if let Some(s) = shot.filter(|s| !shot_taken && out.contains(s.after)) {
            screendump(&monitor, &s.file)?;
            shot_taken = true;
        }
        // A line `@wait TEXT` sends nothing: the session goes on once TEXT
        // has appeared in the output (again, after the previous `@wait`).
        // `@hmp COMMAND` gives QEMU's monitor a command (keys), `@point X
        // Y` moves the tablet to that pixel of the desktop's 1024x768 screen and
        // `@click` presses its left button (`@press` and `@release`
        // hold it down and let go, to drag) (both through QMP, since the
        // human monitor only moves relative mice), `@shot NAME` saves a
        // screenshot as target/NAME.ppm, and `@sleep MS` pauses. `@resize
        // W H` asks for a W x H window as a VNC viewer does, and `@screen
        // W H` tells `@point` the guest's screen is now that size.
        let line = lines.get(sent).copied().unwrap_or("");
        if let Some(w) = line.strip_prefix("@wait ") {
            if let Some(i) = out[waited..].find(w) {
                waited += i + w.len();
                sent += 1;
            }
        } else if let Some(c) = line.strip_prefix("@hmp ") {
            hmp(&monitor, c)?;
            sent += 1;
        } else if let Some(xy) = line.strip_prefix("@point ") {
            let mut v = xy.split(' ').map(|n| n.parse::<u32>().unwrap_or(0));
            let (x, y) = (v.next().unwrap_or(0) * 0x8000 / screen.0, v.next().unwrap_or(0) * 0x8000 / screen.1);
            input_events(
                &qmp,
                &format!(
                    r#"{{"type":"abs","data":{{"axis":"x","value":{x}}}}},{{"type":"abs","data":{{"axis":"y","value":{y}}}}}"#
                ),
            )?;
            sent += 1;
        } else if let Some(wh) = line.strip_prefix("@screen ") {
            let mut v = wh.split(' ').map(|n| n.parse::<u32>().unwrap_or(1));
            screen = (v.next().unwrap_or(1).max(1), v.next().unwrap_or(1).max(1));
            sent += 1;
        } else if let Some(wh) = line.strip_prefix("@resize ") {
            let mut v = wh.split(' ').map(|n| n.parse::<u16>().unwrap_or(0));
            viewer = Some(vnc_resize(&vnc, v.next().unwrap_or(0), v.next().unwrap_or(0))?);
            sent += 1;
        } else if line == "@press" || line == "@release" {
            let down = line == "@press";
            input_events(&qmp, &format!(r#"{{"type":"btn","data":{{"down":{down},"button":"left"}}}}"#))?;
            thread::sleep(Duration::from_millis(50));
            sent += 1;
        } else if line == "@click" {
            for down in [true, false] {
                input_events(&qmp, &format!(r#"{{"type":"btn","data":{{"down":{down},"button":"left"}}}}"#))?;
                thread::sleep(Duration::from_millis(50));
            }
            sent += 1;
        } else if let Some(n) = line.strip_prefix("@shot ") {
            screendump(&monitor, &root().join("target").join(format!("{n}.ppm")))?;
            sent += 1;
        } else if let Some(ms) = line.strip_prefix("@sleep ") {
            thread::sleep(Duration::from_millis(ms.parse().unwrap_or(0)));
            sent += 1;
        } else if sent < lines.len() && prompts(&out) > typed {
            stdin.write_all(format!("{}\r", lines[sent]).as_bytes()).map_err(|e| e.to_string())?;
            stdin.flush().map_err(|e| e.to_string())?;
            sent += 1;
            typed += 1;
        }
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            thread::sleep(Duration::from_millis(100));
            while let Ok(chunk) = rx.try_recv() {
                out.push_str(&strip_ansi(&String::from_utf8_lossy(&chunk).replace('\r', "")));
            }
            for l in out[printed..].lines() {
                println!("  | {l}");
            }
            break s.code().unwrap_or(-1);
        }
        let broken = !allow_crashes
            && (out.contains("panic in cell") || out.contains(") crashed (") || out.contains("sandbox: cell"));
        if broken || start.elapsed() > BOOT_TIMEOUT {
            // Let the rest of the panic message arrive before stopping.
            thread::sleep(Duration::from_millis(500));
            while let Ok(chunk) = rx.try_recv() {
                out.push_str(&strip_ansi(&String::from_utf8_lossy(&chunk).replace('\r', "")));
            }
            let _ = child.kill();
            let _ = child.wait();
            for l in out[printed..].lines() {
                println!("  | {l}");
            }
            return Err(if broken {
                "a cell crashed during the shell session".into()
            } else {
                format!("shell session did not finish within {}s", BOOT_TIMEOUT.as_secs())
            });
        }
        thread::sleep(Duration::from_millis(20));
    };
    drop(viewer);
    Ok((code, out))
}

/// Asks QEMU for a `w` x `h` window as a VNC viewer does when its own
/// window is resized: RFB 3.8 with no authentication, then SetDesktopSize
/// (message 251) with one screen. QEMU passes it to the display device as
/// the window's size (`dpy_set_ui_info`), as it does for a GTK or SDL
/// window. Returns the connection, to be kept open.
fn vnc_resize(path: &Path, w: u16, h: u16) -> Result<std::os::unix::net::UnixStream> {
    let e = |e: std::io::Error| format!("vnc: {e}");
    let mut s = std::os::unix::net::UnixStream::connect(path).map_err(e)?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(e)?;
    let mut version = [0u8; 12];
    s.read_exact(&mut version).map_err(e)?;
    s.write_all(b"RFB 003.008\n").map_err(e)?;
    let mut n = [0u8; 1];
    s.read_exact(&mut n).map_err(e)?;
    let mut types = vec![0u8; usize::from(n[0])];
    s.read_exact(&mut types).map_err(e)?;
    if !types.contains(&1) {
        return Err(format!("vnc: no unauthenticated access offered ({types:?})"));
    }
    s.write_all(&[1]).map_err(e)?;
    let mut result = [0u8; 4];
    s.read_exact(&mut result).map_err(e)?;
    if result != [0; 4] {
        return Err("vnc: security handshake failed".into());
    }
    // ClientInit (shared), then ServerInit: size, pixel format, name.
    s.write_all(&[1]).map_err(e)?;
    let mut init = [0u8; 24];
    s.read_exact(&mut init).map_err(e)?;
    let mut name = vec![0u8; u32::from_be_bytes([init[20], init[21], init[22], init[23]]) as usize];
    s.read_exact(&mut name).map_err(e)?;
    let mut m = vec![251, 0];
    m.extend_from_slice(&w.to_be_bytes());
    m.extend_from_slice(&h.to_be_bytes());
    m.extend_from_slice(&[1, 0]);
    // The screen: id, x, y, w, h, flags.
    m.extend_from_slice(&0u32.to_be_bytes());
    m.extend_from_slice(&[0, 0, 0, 0]);
    m.extend_from_slice(&w.to_be_bytes());
    m.extend_from_slice(&h.to_be_bytes());
    m.extend_from_slice(&0u32.to_be_bytes());
    s.write_all(&m).map_err(e)?;
    Ok(s)
}

/// Phase 2 "done when": boot to the shell, write and read files through
/// the file-system and block cells, and find them again after a reboot.
/// Phase 3 "done when": the block driver crashes at random points during
/// file I/O, and the application sees no failure. Reports recovery times.
fn undo_test() -> Result {
    eprintln!("xtask: kernel-undo test: block driver crashing at random points during file I/O");
    let mut b = Build::new(true, &["qemu-exit", "cells/inject-faults"]);
    b.policy = false;
    let esp = build(&b)?;
    let image = root().join("target").join("undo-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, out) =
        shell_session(&esp, &image, &["stress 40", "kvtest 150", "stress 40", "cat readme.txt", "halt"], None, true)?;
    if code != QEMU_SUCCESS {
        return Err(format!("undo test: exited with status {code}"));
    }
    let clean = out.matches("files written, read back and removed; all correct").count();
    let kv_ok = out.contains("kvtest: 150 keys stored, updated and checked; all correct");
    if clean != 2 || !kv_ok || out.contains("FAILURES") || !out.contains("Welcome to fluid.") {
        return Err("undo test: the shell saw a failure".into());
    }
    let mut times: Vec<u64> = out
        .lines()
        .filter_map(|l| l.split("virtio-blk recovered in ").nth(1))
        .filter_map(|r| r.split(' ').next()?.parse().ok())
        .collect();
    let crashes = out.matches("supervisor: cell virtio-blk crashed").count();
    if times.len() < 5 {
        return Err(format!("undo test: only {} recoveries; the injection is not exercising anything", times.len()));
    }
    if !out.rsplit("supervisor: cell virtio-blk crashed").next().unwrap_or("").contains("virtio-blk recovered in") {
        return Err("undo test: the last crash was not followed by a recovery".into());
    }
    times.sort_unstable();
    let median = times[times.len() / 2];
    let mut rollbacks: Vec<u64> = out
        .lines()
        .filter_map(|l| l.split("kv rolled back to its last checkpoint in ").nth(1))
        .filter_map(|r| r.split(' ').next()?.parse().ok())
        .collect();
    if rollbacks.len() < 5 {
        return Err(format!("undo test: only {} key-value rollbacks", rollbacks.len()));
    }
    rollbacks.sort_unstable();
    eprintln!(
        "xtask: undo test: {} key-value cell crashes rolled back to a copy-on-write checkpoint; \
         rollback min {} us, median {} us, max {} us",
        rollbacks.len(),
        rollbacks[0],
        rollbacks[rollbacks.len() / 2],
        rollbacks[rollbacks.len() - 1]
    );
    eprintln!(
        "xtask: undo test passed: {crashes} driver crashes, no failure seen by the shell; {} recoveries \
         (crash to ready, including crashes during restart) min {} us, median {median} us, max {} us \
         (QEMU TCG, not real hardware)",
        times.len(),
        times[0],
        times[times.len() - 1]
    );
    Ok(())
}

/// Phase 10 "done when": a graphical desktop that idles below 400 MB.
/// Boots, starts the desktop, opens both apps from the launcher with the
/// virtio tablet, types into Notes with the virtio keyboard, and reads
/// the RAM in use and the idle wakeups.
/// QEMU monitor key presses that type `text` (US layout; letters, digits,
/// space and `> . / - _`).
fn sendkeys(text: &str) -> Vec<String> {
    text.chars()
        .map(|c| {
            let key = match c {
                'a'..='z' | '0'..='9' => c.to_string(),
                'A'..='Z' => format!("shift-{}", c.to_ascii_lowercase()),
                ' ' => "spc".into(),
                '>' => "shift-dot".into(),
                '.' => "dot".into(),
                '/' => "slash".into(),
                '-' => "minus".into(),
                '_' => "shift-minus".into(),
                _ => panic!("sendkeys: no key for {c:?}"),
            };
            format!("@hmp sendkey {key}")
        })
        .collect()
}

fn desktop_test() -> Result {
    eprintln!("xtask: desktop test: compositor, virtio keyboard and tablet, two apps started on demand");
    let esp = build(&Build::new(true, &["qemu-exit", "init/test-apps"]))?;
    let image = root().join("target").join("desktop-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let mut script: Vec<String> = Vec::new();
    let mut add = |lines: &[&str]| script.extend(lines.iter().map(|l| l.to_string()));
    add(&[
        "desktop",
        "@wait compositor: desktop started",
        // These tests place windows where they open floating, as before
        // 0.3.0: workspace 1 floats.
        "@hmp sendkey alt-spc",
        "@wait wm: ToggleMode",
        // Input, then load that makes the policy want to move the
        // key-value cell: the move waits until the input has settled.
        "@point 600 500",
        "@click",
        "kvtest 300",
        "@point 100 16",
        "@click",
        "@wait notes: window open",
        "@hmp sendkey shift-h",
        "@hmp sendkey i",
        "@hmp sendkey spc",
        "@hmp sendkey f",
        "@hmp sendkey l",
        "@hmp sendkey u",
        "@hmp sendkey i",
        "@hmp sendkey d",
        "@hmp sendkey ret",
        "@wait notes: line \"Hi fluid\"",
        "@point 175 16",
        "@click",
        "@wait monitor: RAM in use",
        // Once the input has settled, the same load does move it.
        "@sleep 700",
        "kvtest 300",
        "@wait supervisor: moved kv to the sandbox rung",
        // Close Notes with its close button: the app exits and gives its
        // memory back; the launcher starts it again.
        "@point 623 75",
        "@click",
        "@wait supervisor: notes exited",
        "@point 100 16",
        "@click",
        "@wait notes: window open",
        "@hmp sendkey shift-h",
        "@hmp sendkey e",
        "@hmp sendkey l",
        "@hmp sendkey l",
        "@hmp sendkey o",
        "@hmp sendkey spc",
        "@hmp sendkey a",
        "@hmp sendkey g",
        "@hmp sendkey a",
        "@hmp sendkey i",
        "@hmp sendkey n",
        "@hmp sendkey ret",
        "@hmp sendkey shift-w",
        "@hmp sendkey r",
        "@hmp sendkey a",
        "@hmp sendkey p",
        "@hmp sendkey p",
        "@hmp sendkey e",
        "@hmp sendkey d",
        "@hmp sendkey spc",
        "@hmp sendkey t",
        "@hmp sendkey e",
        "@hmp sendkey x",
        "@hmp sendkey t",
        "@hmp sendkey spc",
        "@hmp sendkey i",
        "@hmp sendkey n",
        "@hmp sendkey spc",
        "@hmp sendkey t",
        "@hmp sendkey h",
        "@hmp sendkey e",
        "@hmp sendkey spc",
        "@hmp sendkey n",
        "@hmp sendkey e",
        "@hmp sendkey w",
        "@hmp sendkey spc",
        "@hmp sendkey t",
        "@hmp sendkey o",
        "@hmp sendkey o",
        "@hmp sendkey l",
        "@hmp sendkey k",
        "@hmp sendkey i",
        "@hmp sendkey t",
        "@hmp sendkey comma",
        "@hmp sendkey spc",
        "@hmp sendkey w",
        "@hmp sendkey i",
        "@hmp sendkey t",
        "@hmp sendkey h",
        "@hmp sendkey spc",
        "@hmp sendkey a",
        "@hmp sendkey n",
        "@hmp sendkey t",
        "@hmp sendkey i",
        "@hmp sendkey minus",
        "@hmp sendkey a",
        "@hmp sendkey l",
        "@hmp sendkey i",
        "@hmp sendkey a",
        "@hmp sendkey s",
        "@hmp sendkey e",
        "@hmp sendkey d",
        "@hmp sendkey spc",
        "@hmp sendkey f",
        "@hmp sendkey o",
        "@hmp sendkey n",
        "@hmp sendkey t",
        "@hmp sendkey s",
        "@hmp sendkey dot",
        "@wait notes: line \"Hello again\"",
        // Resize Notes by its bottom-right corner, maximise it with its
        // button, and put it back.
        "@point 712 530",
        "@press",
        "@point 800 600",
        "@sleep 200",
        "@point 860 650",
        "@sleep 200",
        "@release",
        "@wait compositor: Notes is now 708x499",
        "@point 817 135",
        "@click",
        "@wait compositor: Notes is now 1022x704",
        "@sleep 300",
        "@shot desktop-maximized",
        "@point 980 48",
        "@click",
        "@wait compositor: Notes is now 708x499",
        // Drag it by its title bar, 48 moves out and back to where it
        // was, as fast as QMP sends them: the compositor logs its frame
        // times.
        "@drag 300 135",
        "@wait compositor: drag:",
        // Save it (Ctrl+S): the picker, drawn by the documents service,
        // suggests a name; Enter takes it. Notes gets that one file.
        "@hmp sendkey ctrl-s",
        "@wait documents: picker open",
        "@sleep 300",
        "@hmp sendkey ret",
        "@wait notes: saved",
        // The Files app sees it, and makes a folder.
        "@point 248 16",
        "@click",
        "@wait files: window open, first frame",
        "@point 317 226",
        "@click",
        "@hmp sendkey shift-w",
        "@hmp sendkey o",
        "@hmp sendkey r",
        "@hmp sendkey k",
        "@hmp sendkey ret",
        "@wait files: made folder",
        "@sleep 500",
        // The terminal: ush lists the documents, writes one with `>`,
        // appends it to itself with `>>`, moves it onto itself (a no-op),
        // reads it back, shows memory, and reports a missing document.
        "@point 321 16",
        "@click",
        "@wait terminal: window open",
        "@sleep 300",
    ]);
    for cmd in [
        "ls",
        "echo hi from ush > Work/hi.txt",
        "cat Work/hi.txt >> Work/hi.txt",
        "mv Work/hi.txt Work",
        "cat Work/hi.txt",
        "mem",
        "cat nope",
    ] {
        script.extend(sendkeys(cmd));
        script.push("@hmp sendkey ret".into());
        script.push(format!("@wait terminal: $ {cmd}"));
        script.push("@sleep 300".into());
    }
    script.push("@shot desktop-terminal".into());
    let mut add = |lines: &[&str]| script.extend(lines.iter().map(|l| l.to_string()));
    add(&[
        // The hostile test app: every attempt is refused, and its window
        // says whose it is. Crashing it costs its window, nothing else.
        "@point 406 16",
        "@click",
        "@wait intruder: key injection",
        "@sleep 300",
        "@hmp sendkey x",
        "@wait supervisor: cell intruder crashed",
        "@wait intruder: key injection",
        "@sleep 500",
        "@shot desktop-test",
        "mem",
        // Idle: nothing typed or moved for ten seconds.
        "wakeups",
        "@sleep 10000",
        "wakeups",
        "halt",
    ]);
    // `@drag X Y`: press at (X, Y), move 24 steps of 10 pixels right and
    // down, 24 back, and let go.
    let script: Vec<String> = script
        .into_iter()
        .flat_map(|l| match l.strip_prefix("@drag ") {
            Some(xy) => {
                let mut v = xy.split(' ').map(|n| n.parse::<i32>().unwrap_or(0));
                let (x, y) = (v.next().unwrap_or(0), v.next().unwrap_or(0));
                let mut out = vec![format!("@point {x} {y}"), "@press".to_string()];
                for k in (1..=24).chain((0..24).rev()) {
                    out.push(format!("@point {} {}", x + 10 * k, y + 6 * k));
                }
                out.push("@release".to_string());
                out
            }
            None => vec![l],
        })
        .collect();
    let script: Vec<&str> = script.iter().map(String::as_str).collect();
    let (code, out) = shell_session(&esp, &image, &script, None, false)?;
    if let Some(l) = out.lines().find(|l| l.contains("compositor: drag:")) {
        println!("xtask: desktop test: {}", l.trim_start_matches(['|', ' ']));
    }
    if code != QEMU_SUCCESS {
        return Err(format!("desktop test: exited with status {code}"));
    }
    // What Notes saved is on the disk, in the user's documents, whole.
    let on_disk = disk::files(&image)?;
    let saved =
        on_disk.iter().find(|(n, _)| n == "home/note.txt").ok_or("desktop test: home/note.txt not on the disk")?;
    if !saved.1.starts_with(b"Hello again\nWrapped text") {
        return Err(format!("desktop test: home/note.txt holds {:?}", String::from_utf8_lossy(&saved.1)));
    }
    if !on_disk.iter().any(|(n, d)| n == "home/Work/hi.txt" && d == b"hi from ush\nhi from ush\n") {
        return Err("desktop test: ush did not write home/Work/hi.txt".into());
    }
    if !on_disk.iter().any(|(n, _)| n == "home/Work/") {
        return Err("desktop test: the folder home/Work/ is not on the disk".into());
    }
    for w in [
        "virtio-keyboard: ",
        "virtio-tablet: ",
        "started cell notes",
        "started cell monitor",
        "compositor: window of Notes closed",
        "supervisor: notes exited",
        "intruder: system information: refused",
        "intruder: who is cell 1: refused",
        "intruder: launch notes: refused",
        "intruder: key injection: refused",
        "intruder: raw drawing: refused",
        "intruder: guess file handles: refused",
        "intruder: list documents: refused",
        "intruder: open a document by name: refused",
        "intruder: read other windows' trees: refused",
        "intruder: press another window's button: refused",
        "documents: the user gave Notes note.txt for writing",
        "notes: saved note.txt",
        "files: window open, 1 items",
        "files: made folder Work/",
        "compositor: Notes is now 708x499",
        "compositor: Notes is now 1022x704",
        "terminal: Work/",
        "terminal: hi from ush",
        "terminal: memory: ",
        "terminal: ush: cat: nope: no such document",
        "compositor: refused input from Intruder, which is not a driver",
        "compositor: window of Intruder titled \"Notes\" opened",
        "supervisor: deferred moving kv",
        "supervisor: moved kv to the sandbox rung",
    ] {
        if !out.contains(w) {
            return Err(format!("desktop test: expected {w:?} in the output"));
        }
    }
    if out.contains("ALLOWED") {
        return Err("desktop test: the hostile app was allowed something (see ALLOWED above)".into());
    }
    let readings: Vec<(u64, u64, u64)> = out
        .lines()
        .filter_map(|l| {
            let r = l.split("wakeups: ").nth(1)?;
            let n: Vec<u64> = r.split(' ').filter_map(|w| w.parse().ok()).collect();
            (n.len() == 3).then(|| (n[0], n[1], n[2]))
        })
        .collect();
    let [(t0, w0, ms0), (t1, w1, ms1)] = readings[..] else {
        return Err("desktop test: no wakeup readings".into());
    };
    let secs = (ms1 - ms0) as f64 / 1000.0;
    let (ticks, woke) = (t1 - t0, w1 - w0);
    let used = out
        .split("monitor: RAM in use ")
        .nth(1)
        .and_then(|r| r.split(' ').next()?.parse::<u64>().ok())
        .ok_or("desktop test: no RAM reading")?;
    // Usable RAM in use leaves out the substrate's image and the boot
    // memory the substrate never reclaims; count both for the upper bound.
    let after = |key: &str, unit: &str| -> u64 {
        out.split(key).nth(1).and_then(|r| r.split(unit).next()?.trim().rsplit(' ').next()?.parse().ok()).unwrap_or(0)
    };
    let reclaimable = after("usable, ", " MiB reclaimable") * 1024;
    let image = after("reclaimable after boot, image ", " KiB");
    let all = used + reclaimable + image;
    eprintln!(
        "xtask: desktop test: with the desktop and both apps open, {} MiB of usable RAM in use; {} MiB counting \
         the substrate image ({image} KiB) and boot memory not reclaimed ({} MiB) (QEMU, 256 MiB guest)",
        used / 1024,
        all / 1024,
        reclaimable / 1024
    );
    eprintln!(
        "xtask: desktop test: idle for {secs:.1} s: {woke} wakeups ({:.1} per second) and {ticks} timer ticks, \
         including typing the second reading's command (QEMU TCG)",
        woke as f64 / secs
    );
    if all / 1024 >= 400 {
        return Err("desktop test: the desktop uses 400 MiB or more".into());
    }
    eprintln!("xtask: desktop test passed");
    Ok(())
}

/// 0.2.0: the egui apps. Opens each from the launcher, takes a
/// screenshot, and reports what each costs (first frame, memory).
fn apps_test() -> Result {
    eprintln!("xtask: apps test: the egui apps, opened from the launcher");
    let esp = build(&Build::new(true, &["qemu-exit"]))?;
    let image = root().join("target").join("apps-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let script = [
        "desktop",
        "@wait compositor: desktop started",
        // These tests place windows where they open floating, as before
        // 0.3.0: workspace 1 floats.
        "@hmp sendkey alt-spc",
        "@wait wm: ToggleMode",
        // Settings first: the apps opened after it follow its theme.
        "@point 403 16",
        "@click",
        "@wait settings: window open",
        "@sleep 300",
        "@point 172 164",
        "@click",
        "@wait prefs: settings set system theme=dark",
        "@sleep 500",
        "@shot apps-settings",
        "@point 366 106",
        "@click",
        "@wait prefs: settings set settings page=About",
        "@point 100 16",
        "@click",
        "@wait notes: appearance dark",
        "@wait notes: window open",
        "@hmp sendkey shift-h",
        "@hmp sendkey i",
        "@hmp sendkey ret",
        "@wait notes: line \"Hi\"",
        "@sleep 500",
        "@shot apps-notes",
        "@point 175 16",
        "@click",
        "@wait monitor: window open",
        "@sleep 500",
        "@shot apps-monitor",
        "@point 248 16",
        "@click",
        "@wait files: window open, first",
        "@sleep 500",
        "@shot apps-files",
        "@point 321 16",
        "@click",
        "@wait terminal: window open",
        "@sleep 300",
        "@hmp sendkey l",
        "@hmp sendkey s",
        "@hmp sendkey ret",
        "@wait terminal: $ ls",
        "@sleep 500",
        "@shot apps-terminal",
        "mem",
        "halt",
    ];
    let (code, out) = shell_session(&esp, &image, &script, None, false)?;
    if code != QEMU_SUCCESS {
        return Err(format!("apps test: exited with status {code}"));
    }
    for l in out.lines().filter(|l| l.contains("window open, first frame")) {
        eprintln!("xtask: apps test: {}", l.trim_start_matches(['|', ' ']));
    }
    // The theme Settings chose is in the system's settings store, outside
    // the user's documents.
    let on_disk = disk::files(&image)?;
    if !on_disk.iter().any(|(n, d)| n == "settings/system" && d == b"theme=dark\n") {
        return Err("apps test: settings/system does not hold theme=dark".into());
    }
    // And the page it showed last in its own store.
    if !on_disk.iter().any(|(n, d)| n == "settings/settings" && d == b"page=About\n") {
        return Err("apps test: settings/settings does not hold page=About".into());
    }
    eprintln!("xtask: apps test passed");
    Ok(())
}

/// 0.3.0, the desktop workflow: windows tile (dwm's master and stack),
/// the key bindings move and resize them and switch workspaces, text is
/// copied in one app and pasted in another, apps post notifications, the
/// screen follows QEMU's window when it is resized (asked for over VNC,
/// as a viewer does), and Settings fixes it at a resolution instead. The
/// intruder tries the clipboard behind the user's back and a
/// notification passing as the system's.
fn workflow_test() -> Result {
    eprintln!("xtask: workflow test: tiling, bindings, clipboard, notifications, display size");
    let esp = build(&Build::new(true, &["qemu-exit", "init/test-apps"]))?;
    let image = root().join("target").join("workflow-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let mut script: Vec<String> = Vec::new();
    fn add(script: &mut Vec<String>, lines: &[&str]) {
        script.extend(lines.iter().map(|l| l.to_string()));
    }
    add(
        &mut script,
        &[
            "desktop",
            "@wait compositor: desktop started (1024x768",
            // Three apps: each new one takes the master tile, on the left.
            "@point 100 16",
            "@click",
            "@wait notes: window open",
            "@point 175 16",
            "@click",
            "@wait monitor: RAM in use",
            "@point 321 16",
            "@click",
            "@wait terminal: window open",
            "@sleep 500",
            "@shot workflow-tiled",
        ],
    );
    // A notification from the terminal, dismissed with a click.
    script.extend(sendkeys("notify Hello from the terminal"));
    add(
        &mut script,
        &[
            "@hmp sendkey ret",
            "@wait notify: Terminal: Hello",
            "@sleep 500",
            "@shot workflow-notification",
            "@point 840 80",
            "@click",
            "@wait notify: Hello from Terminal dismissed (clicked)",
            // Copy in Notes (bottom of the stack), paste there twice and in
            // the terminal.
            "@point 800 600",
            "@click",
        ],
    );
    script.extend(sendkeys("copy me"));
    add(
        &mut script,
        &[
            "@hmp sendkey ctrl-a",
            "@hmp sendkey ctrl-c",
            "@wait clipboard: notes copied 7 bytes",
            "@hmp sendkey ctrl-v",
            "@wait clipboard: notes pasted 7 bytes",
            "@hmp sendkey ctrl-v",
            "@wait clipboard: notes pasted 7 bytes",
            "@hmp sendkey ret",
            "@wait notes: line \"copy mecopy me\"",
            "@point 200 400",
            "@click",
        ],
    );
    script.extend(sendkeys("echo "));
    add(
        &mut script,
        &[
            "@hmp sendkey ctrl-v",
            "@wait clipboard: terminal pasted 7 bytes",
            "@hmp sendkey ret",
            "@wait terminal: $ echo copy me",
            // The intruder: no clipboard without a key press, and its
            // notification is headed with its own name.
            "@point 407 16",
            "@click",
            "@wait intruder: grant itself the clipboard",
            "@wait notify: Intruder: System update",
            "@sleep 500",
            "@shot workflow-intruder",
            "@point 840 80",
            "@click",
            "@wait notify: System update from Intruder dismissed (clicked)",
            // Bindings (Alt is the default modifier): close the intruder,
            // make the master, widen it, two masters, send one away, look
            // at workspace 2 and back, float and tile again.
            "@hmp sendkey alt-shift-q",
            "@wait compositor: binding Close",
            "@wait supervisor: intruder exited",
            "@hmp sendkey alt-ret",
            "@wait compositor: binding Zoom",
            "@hmp sendkey alt-l",
            "@wait compositor: binding Grow",
            "@hmp sendkey alt-i",
            "@wait compositor: binding MoreMasters",
            "@sleep 300",
            "@shot workflow-masters",
            "@hmp sendkey alt-shift-2",
            "@wait compositor: binding SendTo(1)",
            "@hmp sendkey alt-2",
            "@wait compositor: binding Workspace(1)",
            "@hmp sendkey alt-1",
            "@wait compositor: binding Workspace(0)",
            "@hmp sendkey alt-spc",
            "@wait compositor: binding ToggleMode",
            "@hmp sendkey alt-spc",
            "@wait compositor: binding ToggleMode",
            // QEMU's window grows: the desktop follows, and the tiles fill it.
            "@resize 1280 800",
            "@wait compositor: QEMU's window is now 1280x800",
            "@wait compositor: screen is now 1280x800",
            "@screen 1280 800",
            "@sleep 500",
            "@shot workflow-resized",
            // Settings, on a workspace of its own.
            "@hmp sendkey alt-3",
            "@wait compositor: binding Workspace(2)",
            "@point 489 16",
            "@click",
            "@wait settings: window open",
            "@sleep 500",
            "@shot workflow-settings",
            // Desktop: Super as the modifier, taken at once.
            "@point 223 85",
            "@click",
            "@wait prefs: settings set settings page=Desktop",
            "@sleep 300",
            "@shot workflow-settings-desktop",
            "@point 90 143",
            "@click",
            "@wait prefs: settings set system wm.mod=super",
            "@wait compositor: settings: display follows the window, modifier super",
            "@hmp sendkey alt-1",
            "@hmp sendkey meta_l-1",
            "@wait compositor: binding Workspace(0)",
            "@hmp sendkey meta_l-3",
            "@wait compositor: binding Workspace(2)",
            // Display: a fixed resolution, which a new window size no longer
            // changes.
            "@point 148 85",
            "@click",
            "@wait prefs: settings set settings page=Display",
            "@sleep 300",
            "@shot workflow-settings-display",
            "@point 22 192",
            "@click",
            "@wait prefs: settings set system display=1280x720",
            "@wait compositor: screen is now 1280x720",
            "@screen 1280 720",
            "@resize 1024 768",
            "@wait compositor: QEMU's window is now 1024x768",
            "@sleep 500",
            "@shot workflow-fixed",
            // Every app open (Files too), then idle: what it all costs.
            "@point 248 16",
            "@click",
            "@wait files: window open",
            "@sleep 500",
            "layout",
            "@wait compositor: shadow layout",
            "mem",
            "wakeups",
            "@sleep 10000",
            "wakeups",
            "halt",
        ],
    );
    let script: Vec<&str> = script.iter().map(String::as_str).collect();
    let (code, out) = shell_session(&esp, &image, &script, None, false)?;
    if code != QEMU_SUCCESS {
        return Err(format!("workflow test: exited with status {code}"));
    }
    for want in [
        "intruder: read the clipboard: refused",
        "intruder: fill the clipboard: refused",
        "intruder: grant itself the clipboard: refused",
        "clipboard: refused a paste to intruder: the user did not ask",
        "notify: Intruder: System update",
    ] {
        if !out.contains(want) {
            return Err(format!("workflow test: no {want:?} in the log"));
        }
    }
    if out.contains("ALLOWED") {
        return Err("workflow test: the intruder was allowed something".into());
    }
    // Alt no longer works once Super is the modifier, and a fixed
    // resolution stays when the window changes.
    let after = |a: &str, b: &str| out.split(a).nth(1).is_some_and(|r| r.contains(b));
    let super_part = out.split("modifier super").nth(1).unwrap_or("");
    if super_part.matches("compositor: binding Workspace(0)").count() != 1 {
        return Err("workflow test: Alt still worked after Super became the modifier".into());
    }
    if after("QEMU's window is now 1024x768", "screen is now 1024x768") {
        return Err("workflow test: the screen followed the window with a fixed resolution".into());
    }
    for l in out
        .lines()
        .filter(|l| l.contains("compositor: window of") || l.contains("screen is now") || l.contains("shadow layout"))
    {
        eprintln!("xtask: workflow test: {}", l.trim_start_matches(['|', ' ']));
    }
    // Every app open: RAM, and wakeups while idle (D6).
    let handed = out
        .split("supervisor: memory: ")
        .filter_map(|r| r.split(" KiB handed out by init").next()?.parse::<u64>().ok())
        .last()
        .ok_or("workflow test: no memory reading")?;
    let readings: Vec<(u64, u64)> = out
        .lines()
        .filter_map(|l| {
            let n: Vec<u64> = l.split("wakeups: ").nth(1)?.split(' ').filter_map(|w| w.parse().ok()).collect();
            (n.len() == 3).then(|| (n[1], n[2]))
        })
        .collect();
    let [(w0, ms0), (w1, ms1)] = readings[..] else {
        return Err("workflow test: no wakeup readings".into());
    };
    let rate = (w1 - w0) as f64 * 1000.0 / (ms1 - ms0).max(1) as f64;
    eprintln!(
        "xtask: workflow test: with every app open (5 apps on 3 workspaces), {} MiB handed out by init; idle for {:.1} s: {} wakeups ({rate:.1} per second)",
        handed / 1024,
        (ms1 - ms0) as f64 / 1000.0,
        w1 - w0
    );
    if rate > 1.0 {
        return Err(format!("workflow test: {rate:.1} wakeups per second while idle"));
    }
    // 82 MiB in 0.3.0; a third more fails, so a regression shows here
    // long before the design's 200–400 MB idle target.
    if handed / 1024 > 110 {
        return Err(format!("workflow test: {} MiB in use with every app open (budget 110 MiB)", handed / 1024));
    }
    // A saved size larger than virtio-vga's 8 MiB framebuffer (what
    // Settings offered in 0.3.0) is cut to what fits, instead of
    // crashing the compositor.
    disk::create(&image, &[("readme.txt", WELCOME), ("settings/system", b"display=1920x1200\n")])?;
    let (code, out) = shell_session(
        &esp,
        &image,
        &["desktop", "@wait compositor: desktop started", "@sleep 300", "@shot workflow-largest", "halt"],
        None,
        false,
    )?;
    if code != QEMU_SUCCESS || !out.contains("desktop started (1920x1092, as set in Settings)") {
        return Err(format!("workflow test: a saved 1920x1200 did not become 1920x1092 (status {code})"));
    }
    eprintln!("xtask: workflow test: a saved 1920x1200 screen is cut to 1920x1092, the most the framebuffer holds");
    eprintln!("xtask: workflow test passed");
    Ok(())
}

/// A screen reader (the test-only `reader` cell) saves what the user
/// typed in Notes through the file picker, and opens it again, by the
/// accessibility service alone: it reads Notes' tree (from egui's
/// AccessKit output) and the picker's (drawn in-house), and presses,
/// types and chooses there without the pointer or the keyboard.
fn access_test() -> Result {
    eprintln!("xtask: access test: a screen reader saves and opens a file through the picker");
    let esp = build(&Build::new(true, &["qemu-exit", "init/test-apps"]))?;
    let image = root().join("target").join("access-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let mut script = vec![
        "desktop",
        "@wait compositor: desktop started",
        "@hmp sendkey alt-spc",
        "@wait wm: ToggleMode",
        "@point 100 16",
        "@click",
        "@wait notes: window open",
    ];
    // Typed by the user; the reader acts once it sees the words.
    for k in ["r", "e", "a", "d", "e", "r", "spc", "t", "e", "s", "t"] {
        script.push(match k {
            "spc" => "@hmp sendkey spc",
            k => Box::leak(format!("@hmp sendkey {k}").into_boxed_str()),
        });
    }
    script.extend(["@wait reader: done", "@sleep 300", "@shot access-notes", "halt"]);
    let (code, out) = shell_session(&esp, &image, &script, None, false)?;
    if code != QEMU_SUCCESS {
        return Err(format!("access test: exited with status {code}"));
    }
    for want in [
        "access: reader is assistive",
        "reader: listening",
        "reader: press button \"Save\" in notes",
        "reader: documents shows \"Save a document from Notes\"",
        "reader: type into text field \"Name\" in documents",
        "reader: press button \"Save\" in documents",
        "documents: the user gave Notes reader.txt for writing",
        "notes: saved reader.txt (11 bytes)",
        "reader: press button \"Clear\" in notes",
        "reader: press list item \"reader.txt\" in documents",
        "documents: the user gave Notes reader.txt for reading",
        "notes: opened reader.txt (11 bytes)",
        "reader: done: Notes shows the saved text again",
    ] {
        if !out.contains(want) {
            return Err(format!("access test: no {want:?} in the log"));
        }
    }
    let on_disk = disk::files(&image)?;
    if !on_disk.iter().any(|(n, d)| n == "home/reader.txt" && d == b"reader test") {
        return Err("access test: home/reader.txt does not hold \"reader test\"".into());
    }
    for l in out.lines().filter(|l| l.contains("reader: ")) {
        eprintln!("xtask: access test: {}", l.trim_start_matches(['|', ' ']));
    }
    eprintln!("xtask: access test passed");
    Ok(())
}

/// A cell restarted from scratch attaches its frames to its servers
/// again: the shell crashes itself, natively and in the sandbox (where the
/// attach is a direct call), and must come back and work.
/// The sound cell plays a tone into QEMU's WAV backend; the test reads
/// the file back and measures the tone's pitch from its zero crossings.
fn audio_test() -> Result {
    if !has_virtio_sound() {
        eprintln!("xtask: audio test skipped: this QEMU has no virtio-sound-pci (QEMU 8.2 or later has it)");
        return Ok(());
    }
    eprintln!("xtask: audio test: the sound cell starts on demand and plays a 440 Hz tone");
    let esp = build(&Build::new(true, &["qemu-exit"]))?;
    let image = root().join("target").join("audio-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let wav = root().join("target").join("audio-test.wav");
    let _ = fs::remove_file(&wav);
    *AUDIODEV.lock().unwrap() =
        Some(format!("wav,path={},out.frequency=48000,out.channels=2,out.format=s16", wav.display()));
    let result = shell_session(&esp, &image, &["beep 440 500", "halt"], None, false);
    *AUDIODEV.lock().unwrap() = None;
    let (code, out) = result?;
    let clean = without_logs(&out);
    if code != QEMU_SUCCESS || !clean.contains("beep: played 24000 frames of a 440 Hz tone") {
        return Err(format!("audio test: the tone was not played (status {code})"));
    }
    let data = fs::read(&wav).map_err(|e| format!("{}: {e}", wav.display()))?;
    let (pitch, frames) = wav_pitch(&data).ok_or("audio test: the WAV file holds no tone")?;
    eprintln!(
        "xtask: audio test: QEMU recorded {frames} non-silent frames ({} ms) at {pitch:.1} Hz",
        frames * 1000 / 48_000
    );
    if (pitch - 440.0).abs() > 5.0 || frames < 20_000 {
        return Err(format!("audio test: expected about 24000 frames at 440 Hz, got {frames} at {pitch:.1} Hz"));
    }

    // Device effects happen once (Phase 10): the sound cell crashes after
    // playing a 523 Hz tone, before it replies, and the shell's replay
    // finds the tone in the outbox; then it crashes halfway through a
    // 659 Hz tone, and the replay answers that the tone may have been
    // heard instead of playing it again.
    eprintln!("xtask: audio test: crashes after and during a tone; each tone must be heard at most once");
    let _ = fs::remove_file(&wav);
    *AUDIODEV.lock().unwrap() =
        Some(format!("wav,path={},out.frequency=48000,out.channels=2,out.format=s16", wav.display()));
    let script = ["beep 523 300 crash-after", "beep 659 300 crash-during", "halt"];
    let result = shell_session(&esp, &image, &script, None, true);
    *AUDIODEV.lock().unwrap() = None;
    let (code, out) = result?;
    let clean = without_logs(&out);
    for w in [
        "beep: played 14400 frames of a 523 Hz tone",
        "beep: the sound cell crashed after playing it and was restarted; not played again",
        "beep: the sound cell crashed while playing and was restarted; part of the tone may have been heard",
    ] {
        if code != QEMU_SUCCESS || !clean.contains(w) {
            return Err(format!("audio test: expected {w:?} in the output (status {code})"));
        }
    }
    let data = fs::read(&wav).map_err(|e| format!("{}: {e}", wav.display()))?;
    let left = wav_left(&data).ok_or("audio test: no WAV data")?;
    // Frames of each tone, from the length of each half wave (48000 / f / 2
    // samples: 45.9 at 523 Hz, 36.4 at 659 Hz).
    let (mut f523, mut f659) = (0, 0);
    let mut run = 0usize;
    for i in 1..left.len() {
        run += 1;
        if left[i] == 0 || (left[i - 1] < 0) != (left[i] < 0) {
            match run {
                44..=47 => f523 += run,
                35..=38 => f659 += run,
                _ => {}
            }
            run = 0;
        }
    }
    eprintln!(
        "xtask: audio test: QEMU recorded {f523} frames at 523 Hz (one tone is 14400) and {f659} at 659 Hz (a crash \
         cut it short; one tone is 14400)"
    );
    if !(13_000..=15_500).contains(&f523) {
        return Err(format!("audio test: the 523 Hz tone was heard for {f523} frames, not once (14400)"));
    }
    if f659 == 0 || f659 > 14_400 {
        return Err(format!("audio test: the interrupted 659 Hz tone was heard for {f659} frames"));
    }
    Ok(())
}

/// The left channel of a 16-bit stereo WAV file.
fn wav_left(wav: &[u8]) -> Option<Vec<i16>> {
    let mut at = 12;
    let data = loop {
        let id = wav.get(at..at + 4)?;
        let len = u32::from_le_bytes(wav.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        if id == b"data" {
            let end = if len == 0 { wav.len() } else { (at + 8 + len).min(wav.len()) };
            break &wav[at + 8..end];
        }
        at += 8 + len;
    };
    Some(data.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]])).collect())
}

/// The pitch of the non-silent part of a 16-bit stereo WAV file, from
/// the left channel's sign changes, and how many frames it spans.
fn wav_pitch(wav: &[u8]) -> Option<(f64, usize)> {
    // Find the `data` chunk after the RIFF header.
    let mut at = 12;
    let data = loop {
        let id = wav.get(at..at + 4)?;
        let len = u32::from_le_bytes(wav.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        if id == b"data" {
            // QEMU fills in the length when it closes the file.
            let end = if len == 0 { wav.len() } else { (at + 8 + len).min(wav.len()) };
            break &wav[at + 8..end];
        }
        at += 8 + len;
    };
    let left: Vec<i16> = data.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]])).collect();
    let first = left.iter().position(|&s| s != 0)?;
    let last = left.iter().rposition(|&s| s != 0)?;
    let tone = &left[first..=last];
    let mut crossings = 0usize;
    let (mut first_cross, mut last_cross) = (None, 0);
    for i in 1..tone.len() {
        if (tone[i - 1] < 0) != (tone[i] < 0) {
            crossings += 1;
            first_cross.get_or_insert(i);
            last_cross = i;
        }
    }
    let first_cross = first_cross?;
    if crossings < 3 {
        return None;
    }
    // Two sign changes per period.
    let periods = (crossings - 1) as f64 / 2.0;
    Some((periods * 48_000.0 / (last_cross - first_cross) as f64, tone.len()))
}

/// 0.1.1, recovery fixes, each with a fault injected:
///
/// * Quarantine across clients: `ping`'s `poison 13` crashes it every
///   time. Sent by the pinger, it is replayed eight times and then
///   quarantined, by the pinger's stub and by the supervisor for every
///   client: the store cell, a second client, is refused without a crash.
///   Once in the sandbox (the host reports the request) and once on the
///   address-space rung (the cell's request note).
/// * Bug reports: the sandbox trap of `ping`'s own thread names the
///   request and the panic message.
/// * Outbox overflow: a request that makes 100 irreversible calls (as
///   many as the log holds) crashes and replays without sending any
///   again; one that makes 101 is refused at the 101st, which is not sent.
/// * A fault in the sandbox host's own code recovers only the cells its
///   thread was serving (the shell and the store), not the whole sandbox.
fn recovery_test() -> Result {
    eprintln!("xtask: recovery test (0.1.1): quarantine, bug reports, outbox overflow, host faults");
    let image = root().join("target").join("recovery-test.img");
    let run = |sandbox: &'static str, features: &[&str], script: &[&str], log: &str| -> Result<String> {
        let mut b = Build::new(true, features);
        b.policy = false;
        b.sandbox = sandbox;
        let esp = build(&b)?;
        disk::create(&image, &[("readme.txt", WELCOME)])?;
        let (code, out) = shell_session(&esp, &image, script, None, true)?;
        let _ = fs::write(root().join("target").join(log), &out);
        if code != QEMU_SUCCESS {
            return Err(format!("recovery test: exited with status {code} (see target/{log})"));
        }
        Ok(out)
    };
    let expect = |out: &str, what: &[&str], log: &str| -> Result {
        let clean = without_logs(out);
        for w in what {
            if !out.contains(w) && !clean.contains(w) {
                return Err(format!("recovery test: expected {w:?} in the output (see target/{log})"));
            }
        }
        Ok(())
    };
    let poison = ["bench poison 5", "bench poison 13", "store poison 13", "bench poison 5"];
    for (sandbox, rung, log) in
        [("console,ping", "sandbox", "recovery-sandbox.log"), ("", "address-space rung", "recovery-native.log")]
    {
        let mut script = poison.to_vec();
        if sandbox.is_empty() {
            script.extend(["bench outbox 100", "bench outbox 101"]);
        }
        script.push("halt");
        let out = run(sandbox, &["qemu-exit"], &script, log)?;
        expect(
            &out,
            &[
                "bench poison 5: ping answered 5",
                "crashed its server 9 times in a row; quarantined",
                "supervisor: operation 5 crashed ping 9 times in a row; quarantined for every client",
                "bench poison 13: refused, the request is quarantined",
                "store poison 13: refused, the request is quarantined",
            ],
            log,
        )?;
        // Count the supervisor's crash lines, not the cell's panic text: the
        // panic is printed by the dying cell and can interleave on the
        // serial line with the supervisor's own output.
        let crashes = out.matches("supervisor: cell ping crashed").count();
        if crashes != 9 {
            return Err(format!("recovery test: ping crashed {crashes} times in the {rung}, not 9 (see target/{log})"));
        }
        eprintln!(
            "xtask: recovery test: in the {rung}, poison 13 crashed ping 9 times from the pinger, then the store \
             cell's identical request was refused without a crash"
        );
        if sandbox.is_empty() {
            expect(
                &out,
                &[
                    "bench outbox 100: the pinger crashed after its calls and replayed; ping counted 100",
                    "bench outbox 101: refused cleanly (outbox full) after 100 calls; nothing lost",
                ],
                log,
            )?;
            eprintln!(
                "xtask: recovery test: 100 irreversible calls in one request replayed from the outbox (ping counted \
                 100, not 200); the 101st was refused before it was sent"
            );
        } else {
            let report = out
                .lines()
                .find(|l| l.contains("bug report: cell=ping"))
                .ok_or(format!("recovery test: no bug report for ping (see target/{log})"))?;
            for w in ["op=5 args=0xd,0x0,0x0,0x0", "panic=\"poison(13): this request crashes the cell every time\""] {
                if !report.contains(w) {
                    return Err(format!("recovery test: the bug report lacks {w:?}: {report}"));
                }
            }
            eprintln!("xtask: recovery test: the bug report names the request and the panic: {report}");
        }
    }

    // A fault in the host's own code while it serves the store cell on
    // the shell's thread: those two recover, the rest keeps running.
    let log = "recovery-hostfault.log";
    let out = run(
        "console,shell,store,ramdisk",
        &["qemu-exit", "cells/host-fault"],
        &["store test 20", "hostfault", "store test 20", "halt"],
        log,
    )?;
    expect(
        &out,
        &[
            "sandbox: faulting in the host's own code (planted",
            "on shell's thread; recovering shell, store only",
            "store: 20 keys put and read back; all correct",
        ],
        log,
    )?;
    if out.matches("store: 20 keys put and read back; all correct").count() != 2 {
        return Err(format!(
            "recovery test: the store did not work before and after the host fault (see target/{log})"
        ));
    }
    if out.contains("supervisor: cell sandbox crashed") {
        return Err(format!("recovery test: the whole sandbox restarted after a host fault (see target/{log})"));
    }
    if out.matches("fluid shell. Type help for commands.").count() != 2 {
        return Err(format!("recovery test: the shell did not come back once, cleanly (see target/{log})"));
    }
    eprintln!("xtask: recovery test: a fault in the host's own code recovered the shell and the store only");
    Ok(())
}

fn restart_test() -> Result {
    eprintln!("xtask: restart test: the shell crashes and restarts from scratch; the outbox replays exactly once");
    for sandbox in ["", "console,shell"] {
        let mut b = Build::new(true, &["qemu-exit"]);
        b.policy = false;
        b.sandbox = sandbox;
        let esp = build(&b)?;
        let image = root().join("target").join("restart-test.img");
        disk::create(&image, &[("readme.txt", WELCOME)])?;
        // On the address-space rung the pinger has its outbox: each
        // `bench outbox` request bumps ping's counter and then crashes the
        // pinger, whose replay must not bump it again.
        let script: &[&str] = if sandbox.is_empty() {
            &["crash", "ls", "bench outbox", "bench crash", "kv attach", "kvtest 20", "halt"]
        } else {
            &["crash", "ls", "halt"]
        };
        let (code, out) = shell_session(&esp, &image, script, None, true)?;
        // After the shell's panic: the prompt before `crash` may have a
        // log line (the compositor's, which starts later since 0.3.0)
        // between it and the command.
        let after = out.split_once("crash requested").map_or("", |(_, a)| a);
        let rung = if sandbox.is_empty() { "address-space rung" } else { "sandbox" };
        if code != QEMU_SUCCESS || !after.contains("readme.txt  85 bytes") || after.contains("attach console buffer") {
            return Err(format!("restart test: the shell did not come back in the {rung} (status {code})"));
        }
        eprintln!("xtask: restart test: the shell crashed and came back in the {rung}");
        if sandbox.is_empty() {
            let clean = without_logs(&out);
            for w in [
                "ping counted 1 then 2; the replays did not bump again",
                "bench: the pinger cell crashed and was restarted",
                "kv attach: kv crashed taking a frame, rolled back, and took the next one",
                "kvtest: 20 keys stored, updated and checked; all correct",
            ] {
                if !clean.contains(w) {
                    return Err(format!("restart test: expected {w:?} in the output"));
                }
            }
            eprintln!(
                "xtask: restart test: the pinger crashed after each of two irreversible calls to ping; its \
                 replays took ping's answers from the outbox, so ping counted 1 then 2"
            );
        }
    }
    Ok(())
}

/// Gives QEMU's monitor one command and waits for its next prompt.
fn hmp(monitor: &Path, command: &str) -> Result {
    use std::os::unix::net::UnixStream;
    let mut m = UnixStream::connect(monitor).map_err(|e| format!("monitor: {e}"))?;
    m.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    m.write_all(format!("{command}\n").as_bytes()).map_err(|e| e.to_string())?;
    // The banner and first prompt, then the command's own prompt.
    let mut seen = Vec::new();
    let mut buf = [0u8; 512];
    while seen.windows(6).filter(|w| w == b"(qemu)").count() < 2 {
        match m.read(&mut buf) {
            Ok(n @ 1..) => seen.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    Ok(())
}

/// Sends input events (QMP `input-send-event`, JSON objects separated by
/// commas) and waits for QEMU to take them.
fn input_events(qmp: &Path, events: &str) -> Result {
    use std::os::unix::net::UnixStream;
    let mut m = UnixStream::connect(qmp).map_err(|e| format!("qmp: {e}"))?;
    m.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    let cmd = format!(
        "{{\"execute\":\"qmp_capabilities\"}}\n{{\"execute\":\"input-send-event\",\"arguments\":{{\"events\":[{events}]}}}}\n"
    );
    m.write_all(cmd.as_bytes()).map_err(|e| e.to_string())?;
    // The greeting, then one reply per command.
    let mut seen = String::new();
    let mut buf = [0u8; 512];
    while seen.matches("\"return\"").count() + seen.matches("\"error\"").count() < 2 {
        match m.read(&mut buf) {
            Ok(n @ 1..) => seen.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => break,
        }
    }
    if seen.contains("\"error\"") {
        return Err(format!("qmp: {}", seen.trim()));
    }
    Ok(())
}

/// Asks QEMU's monitor for a screenshot (PPM) and waits until it is written.
fn screendump(monitor: &Path, file: &Path) -> Result {
    use std::os::unix::net::UnixStream;
    let _ = fs::remove_file(file);
    let mut m = UnixStream::connect(monitor).map_err(|e| format!("monitor: {e}"))?;
    m.write_all(format!("screendump {}\n", file.display()).as_bytes()).map_err(|e| e.to_string())?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if let Ok(data) = fs::read(file)
            && Ppm::parse(&data).is_some()
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("screendump did not produce an image".into())
}

/// A binary PPM (P6) image, as QEMU's screendump writes it.
struct Ppm {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Ppm {
    fn parse(data: &[u8]) -> Option<Ppm> {
        let mut fields = Vec::new();
        let mut at = 0;
        while fields.len() < 4 {
            while data.get(at)?.is_ascii_whitespace() {
                at += 1;
            }
            let start = at;
            while !data.get(at)?.is_ascii_whitespace() {
                at += 1;
            }
            fields.push(std::str::from_utf8(&data[start..at]).ok()?);
        }
        let (width, height) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
        let pixels = data.get(at + 1..at + 1 + width * height * 3)?.to_vec();
        (fields[0] == "P6" && fields[3] == "255").then_some(Ppm { width, height, pixels })
    }

    fn rgb(&self, x: usize, y: usize) -> [u8; 3] {
        let i = (y * self.width + x) * 3;
        [self.pixels[i], self.pixels[i + 1], self.pixels[i + 2]]
    }
}

fn cells_test() -> Result {
    eprintln!("xtask: cells test: shell, file system and block driver, each a cell in its own address space");
    // Fixed placement, so the crossing cost below is the address-space
    // rung's (the policy would move ping into the sandbox mid-bench).
    let mut b = Build::new(true, &["qemu-exit"]);
    b.policy = false;
    let esp = build(&b)?;
    let image = root().join("target").join("cells-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let expect = |out: &str, what: &[&str]| -> Result {
        for w in what {
            if !out.contains(w) {
                return Err(format!("cells test: expected {w:?} in the output"));
            }
        }
        Ok(())
    };
    let shot = Screenshot { after: "fb: drew the test pattern", file: root().join("target").join("cells-test.ppm") };
    let script = [
        "ls",
        "write note.txt hello fluid",
        "cat note.txt",
        "cat nothing",
        "net",
        "fb",
        "kvtest 150",
        "bench 10000",
        "bench fs",
        "energy 10000",
        "energy 1",
        "trace cat readme.txt",
        "halt",
    ];
    let (code, out) = shell_session(&esp, &image, &script, Some(&shot), false)?;
    trace(&out, &["fs", "virtio-blk", "console"])?;
    expect(
        &out,
        &[
            "supervisor: 20 cells running",
            "supervisor: virtio-net: device DMA confined to its I/O space (IOMMU)",
            "net: 10.0.2.2 is at 52:55:0a:00:02:02",
            "supervisor: virtio-blk: device DMA confined to its I/O space (IOMMU)",
            "virtio-blk: self-check: DMA blocked once its mapping was removed",
            "readme.txt  85 bytes",
            "wrote 11 bytes to note.txt",
            "fluid> cat note.txt\nhello fluid\n",
            "nothing: not found",
            "kvtest: 150 keys stored, updated and checked; all correct",
        ],
    )?;
    if code != QEMU_SUCCESS {
        return Err(format!("cells test: first boot exited with status {code}"));
    }
    // Energy budgets (Phase 10): the same work spent part of a 10 s
    // budget, and all of a 1 ms one, across shell, pinger and ping.
    let spent: Vec<&str> = out.lines().filter(|l| l.starts_with("energy: budget")).collect();
    match spent[..] {
        [big, small] if big.contains(" us spent;") && small.contains("spent, the rest ran as background work") => {
            eprintln!("xtask: cells test: energy budgets: {big} | {small}")
        }
        _ => return Err(format!("cells test: energy budgets not accounted as expected: {spent:?}")),
    }
    // What frame handover could save on the file path (Phase 10).
    match out.lines().find(|l| l.starts_with("bench fs: ") && l.contains(" cycles per read")) {
        Some(l) => eprintln!("xtask: cells test: {} (QEMU TCG)", &l[10..]),
        None => return Err("cells test: no `bench fs` result".into()),
    }
    let (native, local) = pinger(&out)?;
    eprintln!(
        "xtask: crossing cost per call: address-space rung (IPC between two cells) {native} cycles; \
         the same call inside one native cell {local} cycles"
    );
    // The shell's pattern, as the virtual display shows it (the
    // compositor before the desktop starts): background, then red, green
    // and blue bars at the shell's positions.
    let img = Ppm::parse(&read(&shot.file)?).ok_or("cells test: bad screenshot")?;
    if (img.width, img.height) != (800, 600) {
        return Err(format!("cells test: display is {}x{}, expected 800x600", img.width, img.height));
    }
    let (bar, mid) = (800 / 4, 300);
    let expect_px = [(10, 10, [0x10, 0x18, 0x30]), (bar / 4 + bar / 2, mid, [255, 0, 0])];
    let more = [
        (bar / 4 + (bar + bar / 4) + bar / 2, mid, [0, 255, 0]),
        (bar / 4 + 2 * (bar + bar / 4) + bar / 2, mid, [0, 0, 255]),
    ];
    for (x, y, rgb) in expect_px.iter().chain(more.iter()) {
        if img.rgb(*x, *y) != *rgb {
            return Err(format!("cells test: pixel ({x}, {y}) is {:?}, expected {rgb:?}", img.rgb(*x, *y)));
        }
    }
    eprintln!("xtask: cells test: screenshot shows the shell's test pattern");
    eprintln!("xtask: cells test: rebooting with the same disk");
    let (code, out) = shell_session(&esp, &image, &["ls", "cat note.txt", "rm readme.txt", "halt"], None, false)?;
    expect(&out, &["note.txt  11 bytes", "fluid> cat note.txt\nhello fluid\n"])?;
    if code != QEMU_SUCCESS {
        return Err(format!("cells test: second boot exited with status {code}"));
    }
    // Read the disk back on the host with the same format code.
    let files = disk::files(&image)?;
    if files != [("note.txt".to_string(), b"hello fluid".to_vec())] {
        return Err(format!("cells test: disk holds {files:?}"));
    }
    eprintln!("xtask: cells test passed (disk checked on the host too)");
    Ok(())
}

/// `pinger`'s measurement: cycles per call to the ping cell, and per call
/// to the same code inside the pinger.
fn pinger(out: &str) -> Result<(u64, u64)> {
    let line = out
        .lines()
        .find_map(|l| l.split("calls to the ping cell: ").nth(1))
        .ok_or("the shell's bench did not report a measurement")?;
    let n = |s: &str| s.trim_matches(|c: char| !c.is_ascii_digit()).parse::<u64>().map_err(|e| e.to_string());
    let (remote, rest) = line.split_once(" cycles per call").ok_or("bad pinger line")?;
    let local = rest.split("inside one cell: ").nth(1).ok_or("bad pinger line")?;
    Ok((n(remote)?, n(local)?))
}

/// Phase 4's "done when": the same console driver cell, unchanged, runs
/// as an IR cell on the sandbox rung (the shell, on its own rung, talks
/// to it as before), and the crossing cost of each rung is measured.
/// Checks that the shell's `trace` command left one trace line from each
/// of `cells`, all with the trace id the shell reported, and prints them.
fn trace(out: &str, cells: &[&str]) -> Result {
    let id = out
        .lines()
        .find_map(|l| l.strip_prefix("trace ")?.split_once(": shell ran the command"))
        .map(|(id, _)| id.to_string())
        .ok_or("trace: the shell did not report a trace")?;
    let lines: Vec<&str> = out.lines().filter(|l| l.starts_with(&format!("trace {id}: "))).collect();
    for c in cells {
        if !lines.iter().any(|l| l.starts_with(&format!("trace {id}: {c} served"))) {
            return Err(format!("trace: no line from {c} for trace {id}"));
        }
    }
    let touched: std::collections::BTreeSet<&str> =
        lines.iter().filter_map(|l| l.split(": ").nth(1)?.split(' ').next()).collect();
    eprintln!(
        "xtask: trace {id}: one request touched {} ({} traced operations)",
        touched.into_iter().collect::<Vec<_>>().join(", "),
        lines.len() - 1
    );
    Ok(())
}

fn sandbox_test() -> Result {
    eprintln!(
        "xtask: sandbox test: shell, console driver, key-value store, ping and pinger as IR cells in one address \
         space, with per-cell recovery"
    );
    // Fault injection makes the IR key-value cell crash mid-request (and
    // the native block driver, as in the undo test).
    let mut b = Build::new(true, &["qemu-exit", "cells/inject-faults"]);
    b.sandbox = "console,kv,ping,pinger,shell";
    // Fixed placement: with the policy on, the injected kv crashes would
    // demote kv out of the sandbox part way through.
    b.policy = false;
    let esp = build(&b)?;
    let image = root().join("target").join("sandbox-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    // A crash is part of the script (`bench crash`), so the session does
    // not stop at it; the output is checked instead.
    let (code, out) = shell_session(
        &esp,
        &image,
        &[
            "ls",
            "cat readme.txt",
            "kvtest 150",
            "bench 10000",
            "bench crash",
            "cat readme.txt",
            "trace cat readme.txt",
            "bench crash-ping",
            "kv attach",
            "bench 100",
            "halt",
        ],
        None,
        true,
    )?;
    let _ = fs::write(root().join("target").join("sandbox-test.log"), &out);
    trace(&out, &["fs", "virtio-blk", "console"])?;
    let clean = without_logs(&out);
    for w in [
        "supervisor: started cell console (badge 1) in the sandbox",
        "supervisor: started cell kv (badge 5) in the sandbox",
        "supervisor: started cell pinger (badge 8) in the sandbox",
        "in the sandbox (console,kv,ping,pinger,shell)",
        "sandbox: the substrate keeps each cell's slots inside its own window (checked)",
        "direct calls,",
        "readme.txt  85 bytes",
        "Welcome to fluid.",
        "kvtest: 150 keys stored, updated and checked; all correct",
        "kv rolled back to its last checkpoint in",
        "sandbox: kv resumes its server loop",
        "sandbox: cell pinger aborted",
        "sandbox: cell ping aborted",
        "supervisor: started cell shell (badge 9) in the sandbox",
        "supervisor: cell pinger crashed in the sandbox",
        "supervisor: pinger restarted from its initial state",
        "supervisor: pinger recovered in",
        "bench: the pinger cell crashed and was restarted",
        "supervisor: cell ping crashed in the sandbox",
        "supervisor: ping restarted from its initial state",
        "bench: the ping cell crashed in the pinger's call and was restarted",
        "kv attach: kv crashed taking a frame, rolled back, and took the next one",
        "bench: 100 calls to the ping cell",
    ] {
        if !out.contains(w) && !clean.contains(w) {
            return Err(format!("sandbox test: expected {w:?} in the output"));
        }
    }
    if out.contains("supervisor: cell sandbox crashed") {
        return Err("sandbox test: a crashing IR cell took the whole sandbox down".into());
    }
    let after = clean.rsplit("bench: the pinger cell crashed and was restarted").next().unwrap_or("");
    if !after.contains("Welcome to fluid.") {
        return Err("sandbox test: the console driver did not serve the shell after the crash".into());
    }
    let rollbacks = out.matches("kv rolled back to its last checkpoint in").count();
    if code != QEMU_SUCCESS {
        return Err(format!("sandbox test: exited with status {code}"));
    }
    let (sandbox, fused) = pinger(&out)?;
    let host = out
        .lines()
        .find_map(|l| l.split("direct calls, ").nth(1))
        .and_then(|r| r.split(' ').next()?.parse::<u64>().ok())
        .ok_or("the sandbox host did not report its share of direct calls")?;
    eprintln!(
        "xtask: sandbox test passed: {rollbacks} crashes of the IR key-value cell rolled back to its checkpoint, \
         a pinger crash and a ping crash inside a direct call each restarted that cell alone; the IR shell and \
         console driver kept working throughout"
    );
    eprintln!(
        "xtask: crossing cost per call: sandbox rung (direct call through the host) {sandbox} cycles, \
         of which {host} in the host and the rest in IR code; the same call inside one IR cell {fused} cycles \
         (QEMU TCG)"
    );
    Ok(())
}

/// Phase 5's "done when": the placement policy moves a cell between rungs
/// under load without errors, and a trace shows one request across every
/// cell it touched.
///
/// The key-value store starts in its own address space; the shell (an IR
/// cell in the sandbox) loads it with `kvtest`, the policy promotes it to
/// the sandbox mid-test, and the test still checks every key. Two crashes
/// there demote it again, and its table moves with it. `ping` is built as
/// third-party code, so the supervisor refuses to put it in the sandbox
/// even though the build asks for it.
/// Cycles per operation through the ramdisk cell, and inside one cell,
/// from the shell's `store bench`.
fn store_bench(out: &str) -> Result<(u64, u64)> {
    let line = out
        .lines()
        .find_map(|l| l.split("operations through the ramdisk cell: ").nth(1))
        .ok_or("store bench did not report a measurement")?;
    let n = |s: &str| s.trim_matches(|c: char| !c.is_ascii_digit()).parse::<u64>().map_err(|e| e.to_string());
    let (remote, rest) = line.split_once(" cycles each").ok_or("bad store line")?;
    let local = rest.split("inside one cell: ").nth(1).ok_or("bad store line")?;
    Ok((n(remote)?, n(local)?))
}

/// Phase 8 "done when": the storage path (store → ramdisk) fused runs
/// close to the same code compiled as one cell, and a fused group whose
/// ramdisk crashes mid-write recovers as one, with every key intact.
fn fused_test() -> Result {
    eprintln!("xtask: fused test: the storage path on each rung, then crashes inside a fused group");
    let image = root().join("target").join("fused-test.img");
    let configs = [
        ("address-space rung (IPC)", "", ""),
        ("sandbox rung (direct calls through the host)", "console,shell,store,ramdisk", ""),
        ("fused rung", "console,shell,store,ramdisk", "store>ramdisk"),
    ];
    // Cycles first (what each rung costs in time, kernel transitions
    // included), then the fused rung again counting instructions with
    // `-icount`: exact, where cycles under emulation vary by 2x with the
    // host's load.
    let mut runs = Vec::new();
    for (i, &(what, sandbox, fuse)) in configs.iter().chain(&configs[2..]).enumerate() {
        let icount = i == configs.len();
        ICOUNT.store(icount, Ordering::Relaxed);
        let mut b = Build::new(true, &["qemu-exit"]);
        b.policy = false;
        b.sandbox = sandbox;
        b.fuse = fuse;
        let esp = build(&b)?;
        disk::create(&image, &[("readme.txt", WELCOME)])?;
        let (code, out) = shell_session(&esp, &image, &["store test 50", "store bench 200", "halt"], None, false)?;
        let _ = fs::write(root().join("target").join(format!("fused-test-{i}.log")), &out);
        if code != QEMU_SUCCESS || !out.contains("store: 50 keys put and read back; all correct") {
            return Err(format!("fused test ({what}): store test failed or status {code}"));
        }
        if !fuse.is_empty() && !out.contains("supervisor: fused ramdisk into store") {
            return Err("fused test: the supervisor did not fuse ramdisk into store".into());
        }
        let (remote, local) = store_bench(&out)?;
        let unit = if icount { "instructions" } else { "cycles" };
        eprintln!("xtask: {what}: {remote} {unit} per operation; the same code in one cell {local}");
        runs.push((remote, local));
    }
    ICOUNT.store(false, Ordering::Relaxed);
    // The bar until the optimising compiler (Phase 9): fused within 2x of
    // one cell in instructions, and faster than the sandbox rung in time.
    // Every layer of Rust plumbing on the call path costs hundreds of
    // instructions in the unoptimised IR, so "close to one cell" needs
    // that compiler.
    let (fused, local) = runs[3];
    let (sandboxed, fused_cycles) = (runs[1].0, runs[2].0);
    if fused > 2 * local || fused_cycles * 2 > sandboxed {
        return Err(format!(
            "fused test: fused {fused} instructions per operation against one cell's {local}; {fused_cycles} cycles \
             against the sandbox rung's {sandboxed}"
        ));
    }

    eprintln!("xtask: fused test: the ramdisk crashes at random points inside fused calls");
    let mut b = Build::new(true, &["qemu-exit", "cells/inject-faults"]);
    b.policy = false;
    b.sandbox = "console,shell,store,ramdisk";
    b.fuse = "store>ramdisk";
    let esp = build(&b)?;
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, out) = shell_session(&esp, &image, &["store test 300", "halt"], None, true)?;
    let _ = fs::write(root().join("target").join("fused-test-inject.log"), &out);
    let crashes = out.matches("inject: crashing at ramdisk").count();
    let rolled = out.matches("supervisor: ramdisk rolled back").count();
    if code != QEMU_SUCCESS || !out.contains("store: 300 keys put and read back; all correct") {
        return Err(format!("fused test: keys were lost or wrong under crashes (status {code})"));
    }
    if crashes == 0 || rolled < crashes {
        return Err(format!("fused test: {crashes} crashes but {rolled} group rollbacks of the ramdisk"));
    }
    eprintln!(
        "xtask: fused test passed: fused {:.2}x one cell's instructions, {:.1}x faster than the sandbox rung; \
         {crashes} crashes inside fused calls, each rolled back the whole group, all 300 keys correct",
        fused as f64 / local.max(1) as f64,
        sandboxed as f64 / fused_cycles.max(1) as f64
    );
    Ok(())
}

/// Phase 8, the memory-key rung (on an emulated CPU with protection keys):
/// a planted compiler bug lets the store cell's code store outside its
/// memory, into the host's data and into other cells; each store must
/// fault, roll back only the store cell, and leave the others working. Then the cost of
/// the keys on the sandbox rung's storage path, in instructions.
/// ERIM's rule for the sandbox host's binary: every `wrpkru` (0F 01 EF)
/// in it, at any byte offset, is followed by a check of the value
/// written, so a hijacked jump to it cannot set other rights. Opening:
/// `test eax, eax; jz/jnz`. Closing: `mov ecx, eax; and ecx, 3; cmp ecx,
/// 3; je/jne` (key 0, the host's, stays shut). Returns how many there are.
fn checked_gates(b: &Build) -> Result<usize> {
    let host = read(&b.target_dir.join("user").join(KERNEL_TARGET).join(b.profile()).join("sandbox"))?;
    let open = |t: &[u8]| t.len() >= 3 && t[..2] == [0x85, 0xc0] && matches!(t[2], 0x74 | 0x75);
    let close = |t: &[u8]| {
        t.len() >= 9 && t[..8] == [0x89, 0xc1, 0x83, 0xe1, 0x03, 0x83, 0xf9, 0x03] && matches!(t[8], 0x74 | 0x75)
    };
    let mut n = 0;
    for (i, w) in host.windows(3).enumerate() {
        if w == [0x0f, 0x01, 0xef] {
            let tail = &host[i + 3..];
            if !open(tail) && !close(tail) {
                return Err(format!("memory-key test: a wrpkru at offset {i:#x} of the sandbox host is not checked"));
            }
            n += 1;
        }
    }
    if n < 4 {
        return Err(format!("memory-key test: only {n} wrpkru in the sandbox host; its gates are missing"));
    }
    eprintln!("xtask: memory-key test: all {n} wrpkru in the sandbox host are followed by a check of the value");
    Ok(n)
}

fn keys_test() -> Result {
    eprintln!("xtask: memory-key test: a planted compiler bug stores outside the cell");
    let image = root().join("target").join("keys-test.img");
    let sandbox = "console,shell,store,ramdisk";
    let mut b = Build::new(true, &["qemu-exit", "init/planted-bug", "cells/planted-bug"]);
    b.policy = false;
    b.sandbox = sandbox;
    let esp = build(&b)?;
    checked_gates(&b)?;
    PKU.store(true, Ordering::Relaxed);
    ICOUNT.store(true, Ordering::Relaxed);
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let script = ["keytest host", "keytest cells", "store test 50", "store bench 200", "halt"];
    let run = shell_session(&esp, &image, &script, None, true);
    PKU.store(false, Ordering::Relaxed);
    let (code, out) = run?;
    let _ = fs::write(root().join("target").join("keys-test.log"), &out);
    let stopped = out.matches("supervisor: memory key stopped store").count();
    let through = out.matches(": went through").count();
    if code != QEMU_SUCCESS || !out.contains("pku: protection keys on") {
        return Err(format!("memory-key test: status {code}, or no protection keys"));
    }
    // Host data and three other cells' memory: stopped. Its own: allowed.
    if stopped != 4 || through != 1 {
        return Err(format!("memory-key test: {stopped} of 4 stray stores stopped, {through} went through"));
    }
    if !out.contains("store: 50 keys put and read back; all correct") {
        return Err("memory-key test: the other cells did not keep working".into());
    }
    let (keyed, _) = store_bench(&out)?;
    // The same path without keys, same build.
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, out) = shell_session(&esp, &image, &["store bench 200", "halt"], None, false)?;
    ICOUNT.store(false, Ordering::Relaxed);
    if code != QEMU_SUCCESS || !out.contains("pku: absent") {
        return Err(format!("memory-key test: the run without keys failed (status {code})"));
    }
    let (plain, _) = store_bench(&out)?;
    eprintln!(
        "xtask: memory-key test passed: {stopped} stray stores stopped, the store cell alone recovered; \
         sandbox rung {keyed} instructions per operation with keys, {plain} without ({:+.1}%)",
        (keyed as f64 / plain.max(1) as f64 - 1.0) * 100.0
    );
    Ok(())
}

/// A bug report's tuple, as the supervisor prints it.
#[derive(Debug, PartialEq, Eq)]
struct BugReport {
    cell: String,
    trap: String,
    op: String,
    ir: String,
    compiler: String,
    cpu: String,
    opt: String,
    code: String,
}

impl BugReport {
    fn parse(out: &str) -> Option<BugReport> {
        let line = out.lines().find_map(|l| l.split("bug report: ").nth(1))?;
        let field = |k: &str| -> Option<String> {
            let rest = line.split(&format!(" {k}=")).nth(1).or_else(|| line.strip_prefix(&format!("{k}=")))?;
            Some(match rest.strip_prefix('"') {
                Some(q) => q.split('"').next()?.to_string(),
                None => rest.split(' ').next()?.to_string(),
            })
        };
        Some(BugReport {
            cell: field("cell")?,
            trap: field("trap")?,
            op: field("op")?,
            ir: field("ir")?,
            compiler: field("compiler")?,
            cpu: field("cpu")?,
            opt: field("opt")?,
            code: field("code")?,
        })
    }
}

/// Phase 9 "done when": a bug captured on one machine reproduces exactly
/// on another from its report tuple. A planted miscompilation
/// (`planted-clz-bug`) is only reachable without `lzcnt`. Machine A (QEMU's
/// `qemu64`, baseline profile) hits it and prints a bug report; machine B
/// (QEMU's `Haswell`, which has `lzcnt`) does not; built pinned to A's
/// tuple, B compiles the same code (same hash) and fails the same way.
fn bugreport_test() -> Result {
    eprintln!("xtask: bug-report test: capture a miscompilation on one machine, reproduce it on another");
    let image = root().join("target").join("bugreport-test.img");
    let mut b = Build::new(true, &["qemu-exit", "init/planted-clz-bug"]);
    b.policy = false;
    b.sandbox = "console,shell,pinger,ping";
    let script = ["bench check", "halt"];
    let session = |b: &Build, cpu: Option<&str>| -> Result<String> {
        let esp = build(b)?;
        disk::create(&image, &[("readme.txt", WELCOME)])?;
        *CPU.lock().unwrap() = cpu.map(String::from);
        let run = shell_session(&esp, &image, &script, None, true);
        *CPU.lock().unwrap() = None;
        let (code, out) = run?;
        if code != QEMU_SUCCESS {
            return Err(format!("bug-report test: status {code} on {}", cpu.unwrap_or("qemu64")));
        }
        Ok(out)
    };
    const B: &str = "Haswell";

    // Machine A captures the bug.
    let out = session(&b, None)?;
    let _ = fs::write(root().join("target").join("bugreport-a.log"), &out);
    let a = BugReport::parse(&out).ok_or("bug-report test: machine A printed no bug report")?;
    if !out.contains("bench check: the ping cell failed on 0") || a.cell != "ping" || a.cpu != "baseline" {
        return Err(format!("bug-report test: machine A did not hit the planted bug as expected: {a:?}"));
    }
    // The request crashed ping once and on each of three replays, then
    // was quarantined instead of crashing it again (Phase 10).
    // Supervisor lines can cut into these on the shared console.
    let clean = without_logs(&out);
    if !clean.contains("crashed its server 9 times in a row; quarantined")
        || !clean.contains("failed on 0 on every try")
    {
        return Err("bug-report test: the crashing request was not quarantined".into());
    }
    eprintln!("xtask: machine A (qemu64) reported: {a:?}; the request was replayed 8 times, then quarantined");

    // Machine B, lowering for its own CPU, does not.
    let out = session(&b, Some(B))?;
    let _ = fs::write(root().join("target").join("bugreport-b.log"), &out);
    if BugReport::parse(&out).is_some() || !out.contains("the compiled bit counting agrees") {
        return Err("bug-report test: machine B hit the bug without being pinned".into());
    }
    let natural = out
        .lines()
        .find_map(|l| l.split("lowering for CPU profile ").nth(1))
        .and_then(|l| l.split(' ').next())
        .unwrap_or("?")
        .to_string();
    eprintln!("xtask: machine B ({B}) lowers for {natural}: no bug");

    // Machine B, built pinned to A's report.
    let mut pinned = Build::new(true, &["qemu-exit", "init/planted-clz-bug"]);
    pinned.policy = false;
    pinned.sandbox = b.sandbox;
    pinned.lower_cpu = a.cpu.clone();
    pinned.lower_opt = a.opt.clone();
    let compiler = compiler_digest(&pinned)?;
    if compiler != a.compiler {
        return Err(format!("bug-report test: this compiler is {compiler}, the report's {}", a.compiler));
    }
    let out = session(&pinned, Some(B))?;
    let _ = fs::write(root().join("target").join("bugreport-b-pinned.log"), &out);
    let r = BugReport::parse(&out).ok_or("bug-report test: pinned to A's tuple, machine B printed no bug report")?;
    if r != a {
        return Err(format!("bug-report test: machine B's report differs:\n  A: {a:?}\n  B: {r:?}"));
    }
    // The IR hash is the hash of the module that was shipped.
    let ir = read(&b.target_dir.join("ir").join("fluid-cell").join("release").join("ping"))?;
    if !sha256::hex(&ir).starts_with(&a.ir) {
        return Err("bug-report test: the report's IR hash is not the shipped module's".into());
    }
    eprintln!(
        "xtask: bug-report test passed: machine B ({B}, natural profile {natural}) pinned to A's tuple \
         (ir {}, compiler {}, cpu {}, opt {}) compiled identical code ({}) and trapped the same way ({})",
        a.ir, a.compiler, a.cpu, a.opt, a.code, a.trap
    );
    Ok(())
}

/// A software TPM for one QEMU run; stops when dropped.
struct Swtpm(std::process::Child);

impl Swtpm {
    /// Starts swtpm with its state in `target/tpm` (the same device key
    /// on every run, like one machine's TPM). `None` if swtpm is missing.
    fn start() -> Result<Option<Swtpm>> {
        let dir = root().join("target").join("tpm");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let sock = env::temp_dir().join(format!("fluid-swtpm-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let child = match Command::new("swtpm")
            .args(["socket", "--tpm2", "--tpmstate"])
            .arg(format!("dir={}", dir.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", sock.display()))
            .stdout(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        for _ in 0..100 {
            if sock.exists() {
                *TPM.lock().unwrap() = Some(sock);
                return Ok(Some(Swtpm(child)));
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("swtpm did not create its socket".into())
    }
}

impl Drop for Swtpm {
    fn drop(&mut self) {
        if let Some(sock) = TPM.lock().unwrap().take() {
            let _ = fs::remove_file(sock);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Phase 9: the native-code cache. A planted bug crashes the sandbox host,
/// so every cell in the sandbox is loaded again: from the cache, each
/// entry's signature checked first. Run once with a TPM (swtpm) holding
/// the device key, once without (the labelled fallback key) and with one
/// entry tampered with, which must be refused and compiled again.
fn cache_test() -> Result {
    eprintln!("xtask: native-code cache test: the sandbox host crashes and its cells come back from the cache");
    let image = root().join("target").join("cache-test.img");
    // The host faults in its own code while serving the store cell, and
    // again each time the store cell's thread starts: recovering the cell
    // alone does not help, so the whole sandbox restarts (0.1.1; before,
    // any fault in the host restarted it).
    let crash: &[&str] = &["store test 20", "hostfault sticky", "store test 20", "halt"];
    let session = |features: &[&str], tpm: bool, script: &[&str], fresh: bool| -> Result<String> {
        let mut b = Build::new(true, features);
        b.policy = false;
        b.sandbox = "console,shell,store,ramdisk";
        let esp = build(&b)?;
        if fresh {
            disk::create(&image, &[("readme.txt", WELCOME)])?;
        }
        let swtpm = if tpm { Swtpm::start()? } else { None };
        if tpm && swtpm.is_none() {
            eprintln!("xtask: swtpm is not installed; skipping the TPM half of the cache test");
            return Ok(String::new());
        }
        let run = shell_session(&esp, &image, script, None, true);
        drop(swtpm);
        let (code, out) = run?;
        if code != QEMU_SUCCESS {
            return Err(format!("cache test: status {code}"));
        }
        Ok(out)
    };
    let crashed = |out: &str| {
        if out.matches("store: 20 keys put and read back; all correct").count() != 2
            || !out.contains("supervisor: cell sandbox crashed")
        {
            return Err("cache test: the store did not work before and after the sandbox restart".to_string());
        }
        Ok(())
    };
    let setup_ms = |out: &str| -> Vec<String> {
        out.lines()
            .filter_map(|l| l.split("cells set up in ").nth(1))
            .filter_map(|l| l.split(' ').next())
            .map(str::to_string)
            .collect()
    };
    let base = ["qemu-exit", "cells/host-fault"];
    // With a TPM: the first boot compiles and stores the entries in the
    // file system, and they come back from memory after the host crashes.
    let script = [&["@wait codecache: stored"][..], crash].concat();
    let out = session(&base, true, &script, true)?;
    if !out.is_empty() {
        crashed(&out)?;
        let _ = fs::write(root().join("target").join("cache-tpm.log"), &out);
        let loaded = out.matches("loaded from the cache, signature checked (TPM key)").count();
        let stored = out.contains("codecache: stored 4 entries in the file system");
        if !out.contains("tpm: TPM 2.0 found") || loaded != 4 || !stored {
            return Err(format!("cache test: with a TPM, {loaded} of 4 cells came from the cache (stored: {stored})"));
        }
        let ms = setup_ms(&out);
        eprintln!(
            "xtask: with a TPM (swtpm): 4 entries stored on disk; 4 of 4 cells reloaded from the cache after the \
             crash, signatures checked by the TPM; sandbox set up in {} ms at boot (compiling), {} ms after the \
             crash (from the cache; QEMU TCG)",
            ms.first().map_or("?", |s| s.as_str()),
            ms.get(1).map_or("?", |s| s.as_str())
        );
        // The next boot, from the same disk and TPM, with one byte of
        // one stored entry's code flipped: the other three come from the
        // disk, the flipped one is refused and compiled again.
        let mut img = fs::read(&image).map_err(|e| e.to_string())?;
        let at = img.windows(8).position(|w| w == b"FLCODE01").ok_or("cache test: no entry on the disk")?;
        img[at + 4096] ^= 0x01;
        fs::write(&image, &img).map_err(|e| e.to_string())?;
        let out = session(&base, true, &["store test 20", "halt"], false)?;
        let _ = fs::write(root().join("target").join("cache-disk.log"), &out);
        let from_disk = out.matches("loaded from the cache on disk, signature checked (TPM key)").count();
        if !out.contains("codecache: read 4 files") || from_disk != 3 || !out.contains("failed its signature check") {
            return Err(format!("cache test: on the second boot, {from_disk} of 3 untampered entries came from disk"));
        }
        if !out.contains("store: 20 keys put and read back; all correct") {
            return Err("cache test: the store did not work on the second boot".into());
        }
        let read_ms = out.split("from the file system in ").nth(1).and_then(|l| l.split(' ').next()).unwrap_or("?");
        eprintln!(
            "xtask: second boot: 3 of 4 entries loaded from disk ({read_ms} ms to read them), the tampered one \
             refused and compiled again; sandbox set up in {} ms (QEMU TCG)",
            setup_ms(&out).first().map_or("?", |s| s.as_str())
        );
    }
    let out = session(&[&base[..], &["init/tamper-cache"]].concat(), false, crash, true)?;
    crashed(&out)?;
    let _ = fs::write(root().join("target").join("cache-fallback.log"), &out);
    let loaded = out.matches("loaded from the cache, signature checked (fallback key").count();
    if !out.contains("not TPM-backed") || loaded != 3 || !out.contains("store's cache entry failed its signature check")
    {
        return Err(format!("cache test: without a TPM, {loaded} of 3 untampered cells came from the cache"));
    }
    if out.contains("codecache: stored") {
        return Err("cache test: entries signed with the fallback key were stored on disk".into());
    }
    eprintln!(
        "xtask: without a TPM (fallback key, labelled), nothing stored on disk; 3 cells reloaded and the tampered \
         entry refused and compiled again"
    );
    // 0.1.1: the cache's file system never answers; the sandbox starts
    // anyway once the load times out, compiling its cells.
    let out = session(&["qemu-exit", "init/stall-cache-load"], true, &["store test 20", "halt"], true)?;
    if !out.is_empty() {
        let _ = fs::write(root().join("target").join("cache-timeout.log"), &out);
        if !out.contains("codecache: the file system did not answer in")
            || !out.contains("store: 20 keys put and read back; all correct")
        {
            return Err("cache test: the sandbox did not start after the cache load timed out".into());
        }
        eprintln!(
            "xtask: with a file system that never answers, the cache load timed out and the sandbox started \
             without it; sandbox set up in {} ms after the timeout (QEMU TCG)",
            setup_ms(&out).first().map_or("?", |s| s.as_str())
        );
    }
    eprintln!("xtask: cache test passed");
    Ok(())
}

/// Phase 7 "done when": under memory pressure, the pager's ECS reclaim
/// stalls the workload less than the FIFO baseline, with every page's
/// contents intact.
fn reclaim_test() -> Result {
    eprintln!("xtask: reclaim test: a workload touches more pages than its pager keeps resident");
    let esp = build(&Build::new(true, &["qemu-exit"]))?;
    let image = root().join("target").join("reclaim-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, out) = shell_session(&esp, &image, &["reclaim 300", "halt"], None, false)?;
    let _ = fs::write(root().join("target").join("reclaim-test.log"), &out);
    if code != QEMU_SUCCESS {
        return Err(format!("reclaim test: exited with status {code}"));
    }
    let line = |policy: &str| -> Result<String> {
        let tag = format!("pressure: {policy}: ");
        out.lines()
            .find_map(|l| l.find(&tag).map(|i| l[i + tag.len()..].to_string()))
            .ok_or(format!("reclaim test: no result for {policy}"))
    };
    let field = |l: &str, after: &str| -> Result<u64> {
        let words: Vec<&str> = l.split([' ', '(', ',']).filter(|w| !w.is_empty()).collect();
        words
            .windows(2)
            .find(|w| w[1] == after)
            .and_then(|w| w[0].parse().ok())
            .ok_or(format!("reclaim test: no {after:?} in {l:?}"))
    };
    let (fifo, ecs) = (line("fifo")?, line("ecs")?);
    for l in [&fifo, &ecs] {
        if field(l, "data")? != 0 {
            return Err(format!("reclaim test: pages came back wrong: {l}"));
        }
    }
    let (f_faults, e_faults) = (field(&fifo, "faults")?, field(&ecs, "faults")?);
    let (f_us, e_us) = (field(&fifo, "us")?, field(&ecs, "us")?);
    let (f_wb, e_wb) = (field(&fifo, "write-backs")?, field(&ecs, "write-backs")?);
    eprintln!(
        "xtask: reclaim: fifo {f_faults} faults, {f_us} us stalled, {f_wb} write-backs; ecs {e_faults} faults, \
         {e_us} us stalled, {e_wb} write-backs"
    );
    if e_faults >= f_faults || e_us >= f_us {
        return Err("reclaim test: ECS reclaim did not stall the workload less than FIFO".into());
    }
    eprintln!("xtask: reclaim test passed");
    Ok(())
}

fn placement_test() -> Result {
    eprintln!("xtask: placement test: the policy moves the key-value cell between rungs under load");
    let mut b = Build::new(true, &["qemu-exit"]);
    b.sandbox = "console,ping,pinger,shell";
    b.third_party = "ping";
    let esp = build(&b)?;
    let image = root().join("target").join("placement-test.img");
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, out) = shell_session(
        &esp,
        &image,
        &[
            "kvtest 150",
            "@wait supervisor: moved kv to the sandbox rung",
            "kv stats",
            "kv crash",
            "kv crash",
            "@wait supervisor: moved kv to the address-space rung",
            "kv stats",
            "kvtest 150",
            "kv stats",
            "trace cat readme.txt",
            "bench 100",
            "halt",
        ],
        None,
        true,
    )?;
    let _ = fs::write(root().join("target").join("placement-test.log"), &out);
    trace(&out, &["fs", "virtio-blk", "console"])?;
    let clean = without_logs(&out);
    for w in [
        "supervisor: refused to place ping in the sandbox: it is not first-party code",
        "supervisor: started cell ping (badge 7)\n",
        "placement: policy v2 running as ECS systems",
        "placement: kv served",
        "supervisor: moving kv from the address-space rung to the sandbox rung",
        "supervisor: moved kv to the sandbox rung",
        "kv: the key-value cell crashed and was recovered",
        "placement: kv crashed 2 times in the sandbox: demoting it",
        "supervisor: moving kv from the sandbox rung to the address-space rung",
        "supervisor: moved kv to the address-space rung",
        "bench: 100 calls to the ping cell",
        "placement: replayed 16 steps from the journal: same decisions",
    ] {
        if !out.contains(w) && !clean.contains(w) {
            return Err(format!("placement test: expected {w:?} in the output"));
        }
    }
    let ok = clean.matches("kvtest: 150 keys stored, updated and checked; all correct").count();
    if ok != 2 || out.contains("FAILURES") {
        return Err(format!("placement test: {ok} of 2 kvtest runs were correct"));
    }
    // The table moved with the cell both ways: same keys and sum each time.
    let stats: Vec<&str> = clean.lines().filter(|l| l.starts_with("kv: ") && l.contains(" keys, sum ")).collect();
    if stats.len() != 3 || stats.iter().any(|l| *l != stats[0]) || !stats[0].starts_with("kv: 150 keys") {
        return Err(format!("placement test: the key-value table changed across moves: {stats:?}"));
    }
    if out.contains("supervisor: cell sandbox crashed") {
        return Err("placement test: the sandbox host crashed".into());
    }
    if out.contains("REPLAY DIVERGED") {
        return Err("placement test: replaying the policy's journal gave different decisions".into());
    }
    if code != QEMU_SUCCESS {
        return Err(format!("placement test: exited with status {code}"));
    }
    // The configuration `cargo xtask run` boots: every cell in its own
    // address space at first. Drivers own hardware, so they get no
    // dormant sandbox instance (one would claim their interrupt twice).
    eprintln!("xtask: placement test: the default configuration (cargo xtask run)");
    let esp = build(&Build::new(true, &["qemu-exit"]))?;
    disk::create(&image, &[("readme.txt", WELCOME)])?;
    let (code, run_out) =
        shell_session(&esp, &image, &["kvtest 150", "kv stats", "cat readme.txt", "halt"], None, false)?;
    for w in [
        "supervisor: started cell console (badge 1)\n",
        "cells running in their own address spaces, none in the sandbox; placement is dynamic",
        "supervisor: moved kv to the sandbox rung",
        "kvtest: 150 keys stored, updated and checked; all correct",
        "kv: 150 keys",
        "Welcome to fluid.",
    ] {
        if !run_out.contains(w) {
            return Err(format!("placement test (default configuration): expected {w:?} in the output"));
        }
    }
    if code != QEMU_SUCCESS || run_out.contains("not started") {
        return Err(format!("placement test (default configuration): a cell did not start, or status {code}"));
    }
    let moves: Vec<&str> = out.lines().filter(|l| l.starts_with("supervisor: moved kv")).collect();
    for m in &moves {
        eprintln!("xtask: {m}");
    }
    eprintln!(
        "xtask: placement test passed: kv promoted under load and demoted after crashes, its table intact, \
         every kvtest correct; ping kept out of the sandbox as third-party code"
    );
    Ok(())
}

fn gdb(release: bool, check: bool) -> Result {
    let b = Build::new(release, &[]);
    let esp = build(&b)?;
    let mut cmd = qemu(&esp, false)?;
    cmd.args(["-serial", "file:target/gdb-serial.log", "-monitor", "none", "-s", "-S"])
        .current_dir(root())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("qemu: {e}"))?;
    eprintln!("xtask: QEMU paused with a GDB stub on localhost:1234; serial output goes to target/gdb-serial.log");
    let script = root().join("tools").join("gdb.cmd");
    let mut gdb = Command::new(env::var("GDB").unwrap_or_else(|_| "gdb".into()));
    gdb.arg(b.kernel_elf()).arg("-nx").arg("-x").arg(&script);
    let r = if check {
        // Batch mode: stop at kmain, print a backtrace and a field of the
        // boot info, then detach.
        gdb.args(["-batch", "-ex", "bt", "-ex", "print info.memory_map_len"]);
        match gdb.output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                print!("{text}");
                // The stop line may be code inlined into kmain, so look for kmain
                // in the backtrace rather than on the breakpoint line.
                if text.contains("Breakpoint 1, ")
                    && text.contains("substrate::kmain")
                    && text.contains("substrate::_start")
                {
                    eprintln!("xtask: gdb check passed");
                    Ok(())
                } else {
                    Err("gdb did not stop in substrate::kmain with a full backtrace".into())
                }
            }
            Err(e) => Err(format!("gdb: {e}")),
        }
    } else {
        status(&mut gdb, "gdb")
    };
    let _ = child.kill();
    let _ = child.wait();
    r
}

/// Boots an image and returns (exit status, serial output). Output is
/// echoed live, prefixed so it stands apart from xtask's own messages.
fn boot_and_capture(esp: &Path) -> Result<(i32, String)> {
    let mut cmd = qemu(esp, true)?;
    cmd.args(["-serial", "stdio", "-monitor", "none"]).stdout(Stdio::piped()).stdin(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("qemu: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut all = String::new();
        let mut r = BufReader::new(stdout);
        let mut line = Vec::new();
        while r.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
            let text = String::from_utf8_lossy(&line).replace('\r', "");
            // Drop firmware escape sequences from the echo.
            let clean: String = strip_ansi(&text);
            print!("  | {clean}");
            let _ = std::io::stdout().flush();
            all.push_str(&clean);
            line.clear();
        }
        let _ = tx.send(all);
    });
    let start = Instant::now();
    let code = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s.code().unwrap_or(-1);
        }
        if start.elapsed() > BOOT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(format!("QEMU did not exit within {}s", BOOT_TIMEOUT.as_secs()));
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = reader.join();
    Ok((code, rx.recv().unwrap_or_default()))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn test() -> Result {
    eprintln!("xtask: host unit tests");
    status(
        cargo().current_dir(root()).args([
            "test",
            "--package",
            "boot-abi",
            "--package",
            "substrate-core",
            "--package",
            "fluidfs",
            "--package",
            "fontgen",
            "--package",
            "cellir",
            "--package",
            "sandbox-core",
            "--package",
            "supervisor-core",
            "--package",
            "ecs",
            "--package",
            "wm",
            "--package",
            "interfaces",
        ]),
        "host tests",
    )?;
    // The placement invariants, and that every interface shape compiles
    // (`rt` is otherwise only built for cells).
    status(
        cargo().current_dir(root()).args(["test", "--package", "rt", "--lib", "--test", "fused_args"]),
        "rt host tests",
    )?;

    eprintln!("xtask: kernel and user-mode tests under QEMU");
    let esp = build(&Build::new(true, &["ktest"]))?;
    let (code, out) = boot_and_capture(&esp)?;
    if code != QEMU_SUCCESS || !out.contains("ktest: all ") || !out.contains("utest: all ") {
        return Err(format!("kernel or user tests failed (QEMU exit status {code})"));
    }

    eprintln!("xtask: panic-path test under QEMU");
    let esp = build(&Build::new(true, &["ktest-panic"]))?;
    let (code, out) = boot_and_capture(&esp)?;
    if code != QEMU_FAILURE || !out.contains("PANIC: ") || !out.contains("deliberate panic") {
        return Err(format!("panic path misbehaved (QEMU exit status {code}, expected {QEMU_FAILURE})"));
    }
    eprintln!("xtask: exception-path test under QEMU (guard-page fault)");
    let esp = build(&Build::new(true, &["ktest-pagefault"]))?;
    let (code, out) = boot_and_capture(&esp)?;
    if code != QEMU_FAILURE || !out.contains("EXCEPTION: page fault") {
        return Err(format!("page fault not reported (QEMU exit status {code}, expected {QEMU_FAILURE})"));
    }
    cells_test()?;
    sandbox_test()?;
    placement_test()?;
    reclaim_test()?;
    undo_test()?;
    fused_test()?;
    keys_test()?;
    bugreport_test()?;
    cache_test()?;
    desktop_test()?;
    apps_test()?;
    access_test()?;
    workflow_test()?;
    restart_test()?;
    audio_test()?;
    recovery_test()?;
    eprintln!("xtask: all tests passed");
    Ok(())
}

/// Builds the release image from the workspace and from a copy of it in
/// another directory, and compares the artifacts byte for byte.
fn repro() -> Result {
    let ws = root();
    let a = Build {
        release: true,
        features: vec![],
        sandbox: "console,ping,pinger",
        fuse: "",
        policy: true,
        third_party: "",
        lower_cpu: String::new(),
        lower_opt: String::new(),
        workspace: ws.clone(),
        target_dir: ws.join("target/repro-a"),
    };
    let copy_dir = env::temp_dir().join(format!("fluid-repro-{}", std::process::id()));
    let _ = fs::remove_dir_all(&copy_dir);
    copy_tree(&ws, &copy_dir)?;
    let b = Build {
        release: true,
        features: vec![],
        sandbox: "console,ping,pinger",
        fuse: "",
        policy: true,
        third_party: "",
        lower_cpu: String::new(),
        lower_opt: String::new(),
        target_dir: copy_dir.join("target"),
        workspace: copy_dir.clone(),
    };
    build(&a)?;
    build(&b)?;
    let mut ok = true;
    for (x, y, name) in
        [(a.kernel_elf(), b.kernel_elf(), "substrate.elf"), (a.loader_efi(), b.loader_efi(), "BOOTX64.EFI")]
    {
        let (dx, dy) = (read(&x)?, read(&y)?);
        let same = dx == dy;
        ok &= same;
        eprintln!(
            "xtask: {name}: {} bytes, sha256 {} {}",
            dx.len(),
            sha256::hex(&dx),
            if same { "identical" } else { "DIFFERS" }
        );
    }
    if !ok {
        // Which app cell differs, if any (they are built apart from the
        // rest, with fluid's std).
        let apps = |b: &Build| b.target_dir.join("apps").join(APP_TARGET).join("app");
        for name in ["notes", "monitor", "files", "terminal", "settings"] {
            let same = read(&apps(&a).join(name))? == read(&apps(&b).join(name))?;
            eprintln!("xtask: app {name}: {}", if same { "identical" } else { "DIFFERS" });
        }
        eprintln!("xtask: the second build is kept in {} to compare", copy_dir.display());
        return Err("builds are not reproducible".into());
    }
    let _ = fs::remove_dir_all(&copy_dir);
    if ok { Ok(()) } else { Err("builds are not reproducible".into()) }
}

fn read(p: &Path) -> Result<Vec<u8>> {
    fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))
}

fn copy_tree(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name == "target" || name == ".git" {
            continue;
        }
        let (src, dst) = (entry.path(), to.join(&name));
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn ci() -> Result {
    status(cargo().current_dir(root()).args(["fmt", "--all", "--check"]), "cargo fmt --check")?;
    // The rustc backend has its own pinned nightly: run its fmt and
    // clippy through the rustup proxy in its directory.
    for args in [&["fmt", "--check"][..], &["clippy", "--quiet", "--", "-D", "warnings"][..]] {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root().join("codegen")).args(args).env_remove("RUSTUP_TOOLCHAIN").env_remove("RUSTC");
        status(&mut cmd, "codegen fmt/clippy")?;
    }
    for (pkg, target, features) in [
        ("boot-abi", None, ""),
        ("substrate-core", None, ""),
        ("sandbox-core", None, ""),
        ("supervisor-core", None, ""),
        ("ecs", None, ""),
        ("wm", None, ""),
        ("xtask", None, ""),
        ("loader", Some(LOADER_TARGET), ""),
        ("substrate", Some(KERNEL_TARGET), ""),
        ("substrate", Some(KERNEL_TARGET), "ktest"),
        ("fluidfs", None, ""),
        ("fontgen", None, ""),
        ("cellir", None, ""),
        ("rt", Some(KERNEL_TARGET), ""),
        ("interfaces", Some(KERNEL_TARGET), ""),
        ("cells", Some(KERNEL_TARGET), ""),
        ("init", Some(KERNEL_TARGET), ""),
    ] {
        let mut cmd = cargo();
        cmd.current_dir(root()).args(["clippy", "--package", pkg]);
        match target {
            Some(t) => cmd.args(["--target", t]),
            None => cmd.arg("--all-targets"),
        };
        if !features.is_empty() {
            cmd.args(["--features", features]);
        }
        cmd.args(["--", "-D", "warnings"]);
        status(&mut cmd, &format!("clippy {pkg}"))?;
    }
    // The app cells build with fluid's std, for their own target.
    let mut cmd = apps_cargo(&Build::new(false, &[]), "clippy")?;
    cmd.args(["--", "-D", "warnings"]);
    status(&mut cmd, "clippy apps")?;
    size()?;
    test()?;
    gdb(false, true)?;
    repro()
}

/// Lines of privileged code: the substrate, the pure substrate logic and
/// the shared page-table code, without tests, blank lines or comments.
const SUBSTRATE_BUDGET: usize = 10_000;

fn size() -> Result {
    let r = root();
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in ["crates/substrate/src", "crates/substrate-core/src"] {
        for e in fs::read_dir(r.join(dir)).map_err(|e| e.to_string())? {
            let p = e.map_err(|e| e.to_string())?.path();
            if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("ktest.rs") {
                files.push(p);
            }
        }
    }
    files.push(r.join("crates/boot-abi/src/paging.rs"));
    files.sort();
    let mut total = 0;
    for f in &files {
        let text = fs::read_to_string(f).map_err(|e| e.to_string())?;
        let mut n = 0;
        for line in text.lines() {
            // Test and model-checking modules sit at the end of each file.
            if line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(kani)]") {
                break;
            }
            let t = line.trim();
            if !t.is_empty() && !t.starts_with("//") {
                n += 1;
            }
        }
        total += n;
    }
    eprintln!("xtask: substrate size: {total} lines in {} files (budget {SUBSTRATE_BUDGET})", files.len());
    if total > SUBSTRATE_BUDGET { Err("substrate is over its size budget".into()) } else { Ok(()) }
}

fn verify() -> Result {
    // The substrate's data structures, the sandbox host's rules, and the
    // ECS batch plan.
    for c in ["substrate-core", "sandbox-core", "supervisor-core", "ecs", "wm"] {
        status(cargo().current_dir(root().join("crates").join(c)).arg("kani"), &format!("cargo kani ({c})"))?;
    }
    Ok(())
}

/// SHA-256 digests (cellir's implementation).
mod sha256 {
    pub use cellir::sha256::sha256 as digest;

    /// The SHA-256 of `data`, in hex.
    pub fn hex(data: &[u8]) -> String {
        format!("{}", cellir::sha256::Hex(&digest(data)))
    }
}
