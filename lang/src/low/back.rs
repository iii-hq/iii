//! LLVM and its linker, which are in this program.
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::sync::{Mutex, Once};

type P = *mut c_void;
unsafe extern "C" {
    fn LLVMInitializeX86TargetInfo(); fn LLVMInitializeX86Target(); fn LLVMInitializeX86TargetMC(); fn LLVMInitializeX86AsmPrinter();
    fn LLVMInitializeAArch64TargetInfo(); fn LLVMInitializeAArch64Target(); fn LLVMInitializeAArch64TargetMC(); fn LLVMInitializeAArch64AsmPrinter();
    fn LLVMContextCreate() -> P;
    fn LLVMContextDispose(c: P);
    fn LLVMCreateMemoryBufferWithMemoryRange(p: *const c_char, n: usize, name: *const c_char, ends: c_int) -> P;
    fn LLVMParseIRInContext(c: P, b: P, m: *mut P, why: *mut *mut c_char) -> c_int;
    fn LLVMGetTargetFromTriple(t: *const c_char, to: *mut P, why: *mut *mut c_char) -> c_int;
    fn LLVMCreateTargetMachine(t: P, triple: *const c_char, cpu: *const c_char, features: *const c_char, level: c_uint, reloc: c_uint, model: c_uint) -> P;
    fn LLVMDisposeTargetMachine(t: P);
    fn LLVMCreateTargetDataLayout(t: P) -> P;
    fn LLVMSetModuleDataLayout(m: P, d: P);
    fn LLVMDisposeTargetData(d: P);
    fn LLVMCreatePassBuilderOptions() -> P;
    fn LLVMPassBuilderOptionsSetLoopVectorization(o: P, y: c_int);
    fn LLVMPassBuilderOptionsSetSLPVectorization(o: P, y: c_int);
    fn LLVMPassBuilderOptionsSetLoopInterleaving(o: P, y: c_int);
    fn LLVMPassBuilderOptionsSetLoopUnrolling(o: P, y: c_int);
    fn LLVMDisposePassBuilderOptions(o: P);
    fn LLVMRunPasses(m: P, passes: *const c_char, t: P, o: P) -> P;
    fn LLVMGetHostCPUName() -> *mut c_char;
    fn LLVMGetHostCPUFeatures() -> *mut c_char;
    fn LLVMDisposeMessage(m: *mut c_char);
    fn LLVMGetErrorMessage(e: P) -> *mut c_char;
    fn LLVMTargetMachineEmitToMemoryBuffer(t: P, m: P, kind: c_uint, why: *mut *mut c_char, to: *mut P) -> c_int;
    fn LLVMGetBufferStart(b: P) -> *const c_char;
    fn LLVMGetBufferSize(b: P) -> usize;
    fn LLVMDisposeMemoryBuffer(b: P);
    fn LLVMDisposeModule(m: P);
    fn iii_link(args: *const *const c_char, n: usize, mac: bool) -> *mut c_char;
}
fn said(p: *const c_char) -> String { if p.is_null() { "LLVM does not say why".into() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() } }

/// The machine code of a program that is written for LLVM.
pub fn object(text: &str, triple: &str, cpu: &str, quick: bool) -> Result<Vec<u8>, String> {
    // `armv8.2-a` names a version of the processor, which is a feature here.
    let (cpu, features) = match cpu.strip_prefix("armv").and_then(|v| v.strip_suffix("-a")) {
        Some(v) => ("generic".into(), format!("+neon,+v{v}a")),
        None if cpu == "native" => unsafe {
            let (c, f) = (LLVMGetHostCPUName(), LLVMGetHostCPUFeatures());
            let both = (said(c), said(f));
            LLVMDisposeMessage(c);
            LLVMDisposeMessage(f);
            both
        },
        None => (cpu.to_string(), String::new()),
    };
    let features = CString::new(features).unwrap();
    static READY: Once = Once::new();
    READY.call_once(|| unsafe {
        LLVMInitializeX86TargetInfo(); LLVMInitializeX86Target(); LLVMInitializeX86TargetMC(); LLVMInitializeX86AsmPrinter();
        LLVMInitializeAArch64TargetInfo(); LLVMInitializeAArch64Target(); LLVMInitializeAArch64TargetMC(); LLVMInitializeAArch64AsmPrinter();
    });
    let (text, triple, cpu) = (CString::new(text).unwrap(), CString::new(triple).unwrap(), CString::new(cpu).unwrap());
    unsafe {
        let (mut why, mut target, mut module, mut code) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        if LLVMGetTargetFromTriple(triple.as_ptr(), &mut target, &mut why) != 0 { return Err(said(why)) }
        let at = std::time::Instant::now();
        let clock = |w: &str| if std::env::var_os("III_TIMES").is_some() { eprintln!("  {w} {:.1}", at.elapsed().as_secs_f64() * 1e3) };
        let context = LLVMContextCreate();
        // It takes the buffer.
        let b = LLVMCreateMemoryBufferWithMemoryRange(text.as_ptr(), text.as_bytes().len(), c"program".as_ptr(), 1);
        if LLVMParseIRInContext(context, b, &mut module, &mut why) != 0 { return Err(said(why)) }
        clock("parsed");
        let t = LLVMCreateTargetMachine(target, triple.as_ptr(), cpu.as_ptr(), features.as_ptr(), if quick { 0 } else { 3 }, 2, 0);
        let d = LLVMCreateTargetDataLayout(t);
        LLVMSetModuleDataLayout(module, d);
        LLVMDisposeTargetData(d);
        let o = LLVMCreatePassBuilderOptions();
        LLVMPassBuilderOptionsSetLoopVectorization(o, 1);
        LLVMPassBuilderOptionsSetSLPVectorization(o, 1);
        LLVMPassBuilderOptionsSetLoopInterleaving(o, 1);
        LLVMPassBuilderOptionsSetLoopUnrolling(o, 1);
        let e = LLVMRunPasses(module, if quick { c"globaldce" } else { c"default<O3>" }.as_ptr(), t, o);
        LLVMDisposePassBuilderOptions(o);
        if !e.is_null() { return Err(said(LLVMGetErrorMessage(e))) }
        clock("passes");
        if LLVMTargetMachineEmitToMemoryBuffer(t, module, 1, &mut why, &mut code) != 0 { return Err(said(why)) }
        clock("code");
        let v = std::slice::from_raw_parts(LLVMGetBufferStart(code) as *const u8, LLVMGetBufferSize(code)).to_vec();
        LLVMDisposeMemoryBuffer(code);
        LLVMDisposeModule(module);
        LLVMDisposeTargetMachine(t);
        LLVMContextDispose(context);
        Ok(v)
    }
}
pub fn link(args: &[String], mac: bool) -> Result<(), String> {
    // It keeps what it knows in one place for the whole program.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let all: Vec<CString> = args.iter().map(|a| CString::new(a.as_str()).unwrap()).collect();
    let p: Vec<*const c_char> = all.iter().map(|a| a.as_ptr()).collect();
    let w = unsafe { iii_link(p.as_ptr(), p.len(), mac) };
    if w.is_null() { Ok(()) } else { Err(said(w)) }
}
