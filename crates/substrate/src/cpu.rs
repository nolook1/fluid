// SPDX-License-Identifier: MPL-2.0
//! Descriptor tables: the substrate's own GDT, TSS and IDT, and the
//! exception entry stubs. Installed first thing after the serial console,
//! replacing the firmware's tables (which are no longer mapped; see
//! `spec/boot-protocol.md`).

use crate::sync::SpinLock;
use core::arch::{asm, global_asm};
use core::mem::size_of;

// ---------------------------------------------------------------- GDT / TSS

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
/// User selectors (RPL 3). Data precedes code, the order `sysret` expects.
pub const USER_DS: u16 = 0x18 | 3;
pub const USER_CS: u16 = 0x20 | 3;
const TSS_SEL: u16 = 0x28;

/// IST slot (1-based) used for double faults, so a kernel stack overflow
/// still produces a report instead of a triple fault.
const DOUBLE_FAULT_IST: u8 = 1;
const IST_STACK_SIZE: usize = 16 * 1024;

#[repr(C, packed(4))]
struct Tss {
    reserved0: u32,
    rsp: [u64; 3],
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

#[repr(C, align(16))]
struct Stack<const N: usize>([u8; N]);

static mut DOUBLE_FAULT_STACK: Stack<IST_STACK_SIZE> = Stack([0; IST_STACK_SIZE]);

static mut TSS: Tss = Tss {
    reserved0: 0,
    rsp: [0; 3],
    reserved1: 0,
    ist: [0; 7],
    reserved2: 0,
    reserved3: 0,
    // No I/O permission bitmap: user mode gets no port access.
    iomap_base: size_of::<Tss>() as u16,
};

/// Null, kernel code, kernel data, user data, user code, TSS (two slots).
static mut GDT: [u64; 7] = [
    0,
    0x00af_9a00_0000_ffff, // 64-bit code, DPL 0
    0x00cf_9200_0000_ffff, // data, DPL 0
    0x00cf_f200_0000_ffff, // data, DPL 3
    0x00af_fa00_0000_ffff, // 64-bit code, DPL 3
    0,
    0,
];

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

fn tss_descriptor(base: u64, limit: u32) -> (u64, u64) {
    let low = (limit as u64 & 0xffff)
        | (base & 0xff_ffff) << 16
        | 0x89 << 40 // present, 64-bit available TSS
        | ((limit as u64 >> 16) & 0xf) << 48
        | ((base >> 24) & 0xff) << 56;
    (low, base >> 32)
}

// ---------------------------------------------------------------------- IDT

#[derive(Clone, Copy)]
#[repr(C)]
struct Gate {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl Gate {
    const MISSING: Gate =
        Gate { offset_low: 0, selector: 0, ist: 0, attributes: 0, offset_mid: 0, offset_high: 0, reserved: 0 };

    fn interrupt(handler: u64, ist: u8) -> Gate {
        Gate {
            offset_low: handler as u16,
            selector: KERNEL_CS,
            ist,
            attributes: 0x8e, // present, DPL 0, 64-bit interrupt gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

static IDT: SpinLock<[Gate; 256]> = SpinLock::new([Gate::MISSING; 256]);

/// Registers saved by the common entry stub, in push order reversed. The
/// same layout is a thread's saved user context.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl Frame {
    pub const fn zeroed() -> Frame {
        Frame {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9: 0,
            r8: 0,
            rbp: 0,
            rdi: 0,
            rsi: 0,
            rdx: 0,
            rcx: 0,
            rbx: 0,
            rax: 0,
            vector: 0,
            error_code: 0,
            rip: 0,
            cs: 0,
            rflags: 0,
            rsp: 0,
            ss: 0,
        }
    }

    pub fn copy_from(&mut self, other: &Frame) {
        *self = *other;
    }
}

/// `Frame::vector` value marking entry through `syscall`.
pub const SYSCALL_VECTOR: u64 = 0x100;

// Entry stubs for the 32 exception vectors. Vectors that push an error code
// themselves are 8, 10-14, 17, 21, 29, 30; the others push a zero so every
// frame has the same layout.
macro_rules! stubs {
    ($($v:literal $err:literal),* $(,)?) => {
        global_asm!(
            $(
                concat!(".global exception_stub_", $v),
                concat!("exception_stub_", $v, ":"),
                concat!(".if ", $err, " == 0"),
                "    push 0",
                ".endif",
                concat!("    push ", $v),
                "    jmp exception_common",
            )*
            "exception_common:",
            "    push rax", "push rbx", "push rcx", "push rdx", "push rsi", "push rdi", "push rbp",
            "    push r8", "push r9", "push r10", "push r11", "push r12", "push r13", "push r14", "push r15",
            "    mov rdi, rsp",
            // Align the stack for the Rust handler; rbx is callee-saved.
            "    mov rbx, rsp",
            "    and rsp, -16",
            "    cld",
            "    call {handler}",
            "    mov rsp, rbx",
            ".global exception_restore",
            "exception_restore:",
            "    pop r15", "pop r14", "pop r13", "pop r12", "pop r11", "pop r10", "pop r9", "pop r8",
            "    pop rbp", "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rbx", "pop rax",
            // Drop vector and error code.
            "    add rsp, 16",
            "    iretq",
            // `syscall` entry: interrupts are masked (SFMASK), rcx = user
            // rip, r11 = user rflags, rsp still the user stack. Switch to
            // the kernel entry stack and build the same frame an
            // interrupt from user mode would, then share the common path.
            ".global syscall_entry",
            "syscall_entry:",
            "    mov [rip + {user_rsp}], rsp",
            "    mov rsp, [rip + {kstack}]",
            "    push {user_ds}",
            "    push [rip + {user_rsp}]",
            "    push r11",
            "    push {user_cs}",
            "    push rcx",
            "    push 0",
            "    push {sysvec}",
            "    jmp exception_common",
            ".section .rodata",
            ".balign 8",
            "exception_stub_table:",
            $(concat!("    .quad exception_stub_", $v),)*
            ".text",
            handler = sym exception_handler,
            user_rsp = sym USER_RSP_SCRATCH,
            kstack = sym KERNEL_STACK_TOP,
            user_ds = const USER_DS as u64,
            user_cs = const USER_CS as u64,
            sysvec = const SYSCALL_VECTOR,
        );
    };
}

stubs!(
    0 0, 1 0, 2 0, 3 0, 4 0, 5 0, 6 0, 7 0, 8 1, 9 0, 10 1, 11 1, 12 1, 13 1, 14 1, 15 0,
    16 0, 17 1, 18 0, 19 0, 20 0, 21 1, 22 0, 23 0, 24 0, 25 0, 26 0, 27 0, 28 0, 29 1, 30 1, 31 0,
    32 0, 255 0,
    48 0, 49 0, 50 0, 51 0, 52 0, 53 0, 54 0, 55 0, 56 0, 57 0, 58 0, 59 0,
    60 0, 61 0, 62 0, 63 0, 64 0, 65 0, 66 0, 67 0, 68 0, 69 0, 70 0, 71 0,
    72 0, 73 0, 74 0, 75 0, 76 0, 77 0, 78 0, 79 0, 80 0, 81 0, 82 0, 83 0, 84 0, 85 0, 86 0, 87 0,
);

/// Vectors with an entry stub, in the order of `exception_stub_table`.
const STUB_VECTORS: [usize; 74] = {
    let mut v = [0usize; 74];
    let mut i = 0;
    while i < 32 {
        v[i] = i;
        i += 1;
    }
    v[32] = crate::apic::TIMER_VECTOR as usize;
    v[33] = crate::apic::SPURIOUS_VECTOR as usize;
    let mut j = 0;
    while j < 24 {
        v[34 + j] = crate::apic::IRQ_BASE as usize + j;
        j += 1;
    }
    let mut k = 0;
    while k < crate::apic::MSI_COUNT {
        v[58 + k] = crate::apic::MSI_BASE as usize + k;
        k += 1;
    }
    v
};

unsafe extern "C" {
    static exception_stub_table: [u64; 74];
}

const NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "non-maskable interrupt",
    "breakpoint",
    "overflow",
    "bound range exceeded",
    "invalid opcode",
    "device not available",
    "double fault",
    "coprocessor segment overrun",
    "invalid TSS",
    "segment not present",
    "stack-segment fault",
    "general protection fault",
    "page fault",
    "reserved",
    "x87 floating-point error",
    "alignment check",
    "machine check",
    "SIMD floating-point error",
    "virtualisation exception",
    "control protection exception",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection",
    "VMM communication",
    "security exception",
    "reserved",
];

/// Number of breakpoint exceptions taken; lets tests check that a trap
/// returns to the interrupted code.
pub static BREAKPOINTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "sysv64" fn exception_handler(frame: &mut Frame) {
    let v = frame.vector;
    let from_user = frame.cs & 3 == 3;
    let from_idle = !from_user && crate::sched::interrupted_idle(frame);
    if !from_user && !from_idle {
        // Interrupted substrate code (boot path or in-kernel tests).
        match v {
            32 => {
                crate::apic::eoi();
                crate::timer::tick();
            }
            255 => {}
            48..72 => crate::irq::handle(v),
            72..88 => crate::irq::handle_msi(v),
            3 => {
                BREAKPOINTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            _ => kernel_fault(frame),
        }
        return;
    }
    if from_user {
        crate::sched::save_current(frame);
    } else {
        crate::timer::woke();
    }
    match v {
        32 => {
            crate::apic::eoi();
            crate::timer::tick();
            crate::sched::preempt();
        }
        255 => {}
        48..72 => crate::irq::handle(v),
        72..88 => crate::irq::handle_msi(v),
        SYSCALL_VECTOR => crate::syscall::dispatch(crate::sched::current()),
        _ => crate::syscall::user_fault(crate::sched::current(), v, frame.error_code),
    }
    crate::object::reap();
    crate::sched::exit_to(frame, from_idle);
}

/// An exception in substrate code is a substrate bug.
fn kernel_fault(frame: &Frame) -> ! {
    let v = frame.vector as usize;
    let name = NAMES.get(v).copied().unwrap_or("unknown");
    if v == 14 {
        panic!(
            "EXCEPTION: {name} at rip {:#x}, address {:#x}, error {:#x}\n{frame:#x?}",
            frame.rip,
            crate::arch::read_cr2(),
            frame.error_code
        );
    }
    panic!("EXCEPTION: {name} (vector {v}) at rip {:#x}, error {:#x}\n{frame:#x?}", frame.rip, frame.error_code);
}

// ------------------------------------------------------------ kernel stack

const KERNEL_STACK_SIZE: usize = 32 * 1024;
static mut KERNEL_STACK: Stack<KERNEL_STACK_SIZE> = Stack([0; KERNEL_STACK_SIZE]);
/// Read by `syscall_entry`; also loaded into TSS.rsp0.
#[unsafe(no_mangle)]
static mut KERNEL_STACK_TOP: u64 = 0;
/// One CPU only (spec O4): the user stack pointer during `syscall` entry.
static mut USER_RSP_SCRATCH: u64 = 0;

pub fn kernel_stack_top() -> u64 {
    (&raw const KERNEL_STACK) as u64 + KERNEL_STACK_SIZE as u64
}

/// Name of a CPU exception vector.
pub fn exception_name(v: u64) -> &'static str {
    NAMES.get(v as usize).copied().unwrap_or("unknown")
}

/// Loads a complete frame and returns to it with `iretq`.
///
/// # Safety
/// `frame` must be a valid, sanitised return frame on the kernel entry
/// stack, and the current page tables must map its target.
pub unsafe fn return_to(frame: *mut Frame) -> ! {
    // SAFETY: forwarded to the caller.
    unsafe { asm!("mov rsp, {}", "jmp exception_restore", in(reg) frame, options(noreturn)) }
}

const IA32_STAR: u32 = 0xc000_0081;
const IA32_LSTAR: u32 = 0xc000_0082;
const IA32_FMASK: u32 = 0xc000_0084;

unsafe extern "C" {
    fn syscall_entry();
}

/// Enables `syscall` and points it and TSS.rsp0 at the kernel entry stack.
fn init_user_entry() {
    let top = kernel_stack_top();
    // SAFETY: boot CPU, before user mode exists; the MSR values follow the
    // GDT layout above (kernel CS/SS at 0x08/0x10, user base 0x10 so that
    // sysret would use 0x18/0x20). We return with iretq, never sysret.
    unsafe {
        KERNEL_STACK_TOP = top;
        let tss = &raw mut TSS;
        (*tss).rsp[0] = top;
        crate::arch::wrmsr(crate::arch::IA32_EFER, crate::arch::rdmsr(crate::arch::IA32_EFER) | 1);
        crate::arch::wrmsr(IA32_STAR, (KERNEL_CS as u64) << 32 | ((0x10 | 3) as u64) << 48);
        crate::arch::wrmsr(IA32_LSTAR, syscall_entry as *const () as u64);
        // Mask IF, DF, TF and AC on entry.
        crate::arch::wrmsr(IA32_FMASK, 0x200 | 0x400 | 0x100 | 0x4_0000);
    }
}

/// Installs the GDT, TSS and IDT on this CPU. Call once, early, with
/// interrupts masked.
pub fn init() {
    // SAFETY: runs once on the boot CPU before anything else uses these
    // statics; the tables are 'static so the CPU's references stay valid.
    unsafe {
        let df_top = (&raw const DOUBLE_FAULT_STACK) as u64 + IST_STACK_SIZE as u64;
        let tss = &raw mut TSS;
        (*tss).ist[DOUBLE_FAULT_IST as usize - 1] = df_top;
        let (lo, hi) = tss_descriptor(tss as u64, size_of::<Tss>() as u32 - 1);
        let gdt = &raw mut GDT;
        (*gdt)[5] = lo;
        (*gdt)[6] = hi;
        let ptr = DescriptorPointer { limit: (size_of::<[u64; 7]>() - 1) as u16, base: gdt as u64 };
        asm!(
            "lgdt [{ptr}]",
            // Reload CS with a far return, then the data segments.
            "push {cs}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            "mov ds, {ds:e}",
            "mov es, {ds:e}",
            "mov ss, {ds:e}",
            "xor {tmp:e}, {tmp:e}",
            "mov fs, {tmp:e}",
            "mov gs, {tmp:e}",
            "ltr {tss:x}",
            ptr = in(reg) &ptr,
            cs = in(reg) KERNEL_CS as u64,
            ds = in(reg) KERNEL_DS as u32,
            tss = in(reg) TSS_SEL,
            tmp = out(reg) _,
        );
    }

    let mut idt = IDT.lock();
    for (i, &v) in STUB_VECTORS.iter().enumerate() {
        // SAFETY: the table is defined in the global_asm block above.
        let stub = unsafe { exception_stub_table[i] };
        idt[v] = Gate::interrupt(stub, if v == 8 { DOUBLE_FAULT_IST } else { 0 });
    }
    let ptr = DescriptorPointer { limit: (size_of::<[Gate; 256]>() - 1) as u16, base: idt.as_ptr() as u64 };
    // SAFETY: the IDT lives in a static and every installed gate points at
    // a valid stub; vectors without a stub are not present.
    unsafe { asm!("lidt [{}]", in(reg) &ptr, options(nostack, readonly)) };
    drop(idt);
    init_user_entry();
}
