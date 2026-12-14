// SPDX-License-Identifier: MPL-2.0
//! A rustc code-generation backend that emits cell IR (spec/ir.md).
//!
//! Each codegen unit becomes an IR object: functions and data with
//! symbolic references (see `object.rs`). Linking a cell merges the
//! objects of every crate it uses, keeps what is reachable from its
//! exports, assigns memory addresses and table slots, and writes one IR
//! module, which the supervisor validates and compiles at load time.
//!
//! Load with `-Zcodegen-backend=<path to this dylib>` and the
//! `fluid-cell` target (targets/fluid-cell.json), building core with
//! `-Zbuild-std`.
#![feature(rustc_private)]

extern crate rustc_abi;
extern crate rustc_codegen_ssa;
extern crate rustc_data_structures;
extern crate rustc_driver;
extern crate rustc_hir;
extern crate rustc_index;
extern crate rustc_metadata;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;
extern crate rustc_target;

mod codegen;
mod link;
mod object;

use std::any::Any;

use rustc_codegen_ssa::traits::CodegenBackend;
use rustc_codegen_ssa::{CompiledModule, CompiledModules, CrateInfo, ModuleKind};
use rustc_data_structures::unord::UnordMap;
use rustc_middle::dep_graph::{WorkProduct, WorkProductId};
use rustc_middle::mono::MonoItem;
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_session::config::{OutputFilenames, OutputType};

pub struct CellIrBackend;

struct Ongoing {
    modules: Vec<CompiledModule>,
}

impl CodegenBackend for CellIrBackend {
    fn name(&self) -> &'static str {
        "cellir"
    }

    fn target_cpu(&self, _sess: &Session) -> String {
        "generic".into()
    }

    fn codegen_crate<'tcx>(&self, tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
        let partitions = tcx.collect_and_partition_mono_items(());
        let mut modules = Vec::new();
        let mut unsupported: std::collections::BTreeMap<&'static str, usize> = Default::default();
        for cgu in partitions.codegen_units {
            let name = cgu.name().to_string();
            let mut cgu_out =
                codegen::Cgu::new(tcx, format!("{}.{}", tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE), name));
            for (item, _) in cgu.items() {
                match item {
                    MonoItem::Fn(instance) => cgu_out.codegen_fn(*instance),
                    MonoItem::Static(def_id) => cgu_out.codegen_static(*def_id),
                    MonoItem::GlobalAsm(_) => {}
                }
            }
            for (what, n) in &cgu_out.unsupported {
                *unsupported.entry(*what).or_insert(0usize) += n;
            }
            let text = cgu_out.obj.write();
            let path = tcx.output_filenames(()).temp_path_for_cgu(OutputType::Object, &name);
            std::fs::write(&path, text).expect("write object");
            modules.push(CompiledModule {
                name,
                kind: ModuleKind::Regular,
                object: Some(path),
                global_asm_object: None,
                dwarf_object: None,
                bytecode: None,
                assembly: None,
                llvm_ir: None,
                links_from_incr_cache: Vec::new(),
            });
        }
        if !unsupported.is_empty() && std::env::var_os("FLUID_CG_VERBOSE").is_some() {
            eprintln!(
                "cellir: {}: functions compiled to a trap: {unsupported:?}",
                tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE)
            );
        }
        Box::new(Ongoing { modules })
    }

    fn join_codegen(
        &self,
        ongoing: Box<dyn Any>,
        _sess: &Session,
        _incr: Option<&rustc_session::IncrCompSession>,
        _outputs: &OutputFilenames,
        _crate_info: &CrateInfo,
    ) -> (CompiledModules, UnordMap<WorkProductId, WorkProduct>) {
        let ongoing = ongoing.downcast::<Ongoing>().expect("our own codegen result");
        (CompiledModules { modules: ongoing.modules, allocator_module: None }, UnordMap::default())
    }

    fn link(
        &self,
        sess: &Session,
        compiled: CompiledModules,
        crate_info: CrateInfo,
        metadata: rustc_metadata::EncodedMetadata,
        outputs: &OutputFilenames,
    ) {
        use rustc_session::config::CrateType;
        if crate_info.crate_types.iter().all(|t| *t == CrateType::Rlib) {
            rustc_codegen_ssa::back::link::link_binary(
                sess,
                &rustc_codegen_ssa::back::archive::ArArchiveBuilderBuilder,
                compiled,
                crate_info,
                metadata,
                outputs,
                self.name(),
            );
            return;
        }
        // Executables: our own linker over the IR objects of this crate
        // and of every rlib it uses.
        let mut roots = Vec::new();
        for m in &compiled.modules {
            let bytes = std::fs::read(m.object.as_ref().expect("object")).expect("read object");
            roots.push(object::Object::read(&bytes).expect("own object"));
        }
        let mut libs = Vec::new();
        for cnum in &crate_info.used_crates {
            if let Some(src) = crate_info.used_crate_source.get(cnum)
                && let Some(rlib) = &src.rlib
            {
                let bytes = std::fs::read(rlib).expect("read rlib");
                libs.extend(link::archive_objects(&bytes));
            }
        }
        for t in &crate_info.crate_types {
            if *t == CrateType::Rlib {
                continue;
            }
            let out = rustc_session::output::out_filename(sess, *t, outputs, crate_info.local_crate_name);
            let path = out.as_path().to_path_buf();
            match link::link(&roots, &libs) {
                Ok(m) => std::fs::write(&path, cellir::encode(&m)).expect("write module"),
                Err(e) => sess.dcx().fatal(format!("IR link failed: {e}")),
            }
        }
    }
}

/// The entry point rustc looks up in a codegen-backend dylib.
#[unsafe(no_mangle)]
pub fn __rustc_codegen_backend() -> Box<dyn CodegenBackend> {
    Box::new(CellIrBackend)
}
