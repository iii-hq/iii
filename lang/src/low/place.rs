//! A development build on Linux without a linker: the runtime is linked once, with room behind it, and kept. Each
//! program is then put there, at addresses that are known.
use super::llvm::MATH;
use super::quick::{constant, Code, COPY, ZERO};
use super::tree::*;
use cranelift_codegen::binemit::Reloc;
use std::collections::HashMap;
use std::path::Path;

/// Where a program lies: what stays as it is, its code, and what changes. The runtime is below, and a jump on ARM
/// reaches 128 MB.
const FIXED: u64 = 0x100_0000;
const CODE: u64 = 0x200_0000;
const DATA: u64 = 0x600_0000;
/// What the runtime knows of the program, by its place.
const KNOWN: [(&str, u64); 4] = [("parts_n", FIXED), ("code_from", FIXED + 8), ("code_to", FIXED + 16), ("parts", FIXED + 64)];
const LIBC: [&str; 15] = ["getenv", "atoi", "fmod", "qsort", "malloc", "calloc", "realloc", "free", "memcpy", "memset", "memmove", "memchr", "memcmp", "strlen", "abort"];

/// Of the C library, a program calls these by a jump in the base. And there is a part for each of its three places.
#[cfg(llvm)]
fn jumps(arm: bool) -> Result<Vec<u8>, String> {
    use object::write::{Object, Relocation, Symbol, SymbolSection};
    use object::{elf, Architecture, BinaryFormat, Endianness, RelocationFlags, SectionFlags, SectionKind, SymbolFlags, SymbolKind, SymbolScope};
    let mut o = Object::new(BinaryFormat::Elf, if arm { Architecture::Aarch64 } else { Architecture::X86_64 }, Endianness::Little);
    let text = o.add_section(vec![], b"iii_jumps".to_vec(), SectionKind::Text);
    let symbol = |name: String, section, kind| Symbol { name: name.into(), value: 0, size: 0, kind, scope: if section == SymbolSection::Undefined { SymbolScope::Unknown } else { SymbolScope::Linkage }, weak: false, section, flags: SymbolFlags::None };
    for n in LIBC.iter().chain(MATH) {
        let to = o.add_symbol(symbol(n.to_string(), SymbolSection::Undefined, SymbolKind::Unknown));
        let from = o.add_symbol(symbol(format!("iii.{n}"), SymbolSection::Undefined, SymbolKind::Text));
        let at = o.add_symbol_data(from, text, if arm { &[0, 0, 0, 0x14] } else { &[0xe9, 0, 0, 0, 0] }, 16);
        let (r_type, addend) = if arm { (elf::R_AARCH64_JUMP26, 0) } else { (elf::R_X86_64_PLT32, -4) };
        o.add_relocation(text, Relocation { offset: at + !arm as u64, symbol: to, addend, flags: RelocationFlags::Elf { r_type } }).map_err(|e| e.to_string())?;
    }
    for (n, f) in [("iii_fixed", elf::SHF_ALLOC), ("iii_code", elf::SHF_ALLOC | elf::SHF_EXECINSTR), ("iii_data", elf::SHF_ALLOC | elf::SHF_WRITE)] {
        let s = o.add_section(vec![], n.into(), SectionKind::ReadOnlyData);
        o.section_mut(s).flags = SectionFlags::Elf { sh_flags: f.into() };
        o.append_section_data(s, &[1; 16], 16);
    }
    o.write().map_err(|e| e.to_string())
}
fn n16(b: &[u8], at: usize) -> usize { u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) as usize }
fn n32(b: &[u8], at: usize) -> usize { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize }
fn n64(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }
fn set(b: &mut [u8], at: usize, v: u64) { b[at..at + 8].copy_from_slice(&v.to_le_bytes()) }

/// The entries for the three places of the program have to be in the base, because there is no room for more later.
#[cfg(llvm)]
fn script() -> String {
    let same = |names: &str| names.split(' ').map(|n| format!("  {n} : {{ *({n}) }}\n")).collect::<String>();
    let known: String = KNOWN.iter().map(|(n, at)| format!("{n} = {at:#x};\n")).collect();
    format!("PHDRS {{
  table PT_PHDR PHDRS; loader PT_INTERP; still PT_LOAD FILEHDR PHDRS FLAGS(4); text PT_LOAD FLAGS(5); data PT_LOAD FLAGS(6);
  fixed PT_LOAD FLAGS(4); code PT_LOAD FLAGS(5); own PT_LOAD FLAGS(6); dynamic PT_DYNAMIC; stack PT_GNU_STACK FLAGS(6);
}}
{known}SECTIONS {{
  . = 0x400000 + SIZEOF_HEADERS;
  .interp : {{ *(.interp) }} :still :loader
  .dynsym : {{ *(.dynsym) }} :still
{}  .rodata : {{ *(.rodata .rodata.* .eh_frame) }}
  . = ALIGN(0x10000);
  .text : {{ *(.text .text.* iii_jumps) }} :text
{}  . = ALIGN(0x10000);
  .dynamic : {{ *(.dynamic) }} :data :dynamic
  .init_array : {{ *(.init_array .init_array.*) }} :data
  .fini_array : {{ *(.fini_array .fini_array.*) }}
  .got : {{ *(.got) }}
  .got.plt : {{ *(.got.plt) }}
  .data : {{ *(.data .data.*) }}
  .bss : {{ *(.bss .bss.* COMMON) }}
  iii_fixed {FIXED:#x} : {{ *(iii_fixed) }} :fixed
  iii_code {CODE:#x} : {{ *(iii_code) }} :code
  iii_data {DATA:#x} : {{ *(iii_data) }} :own
  /DISCARD/ : {{ *(.comment .note.*) }}
}}
", same(".gnu.version .gnu.version_r .gnu.hash .dynstr .rela.dyn .rela.plt"), same("iii_rt .init .fini .plt"))
}
/// Links the runtime, and keeps it as `base`, with the names in it as `base.names`.
#[cfg(llvm)]
fn base(dir: &Path, arm: bool) -> Result<(), String> {
    let fault = |e: std::io::Error| format!("{}: {e}", dir.display());
    let s = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
    let id = std::process::id();
    let (jump, out) = (dir.join(format!("jumps.{id}")), dir.join(format!("base.{id}")));
    std::fs::write(&jump, jumps(arm)?).map_err(fault)?;
    let (m, ld) = if arm { ("aarch64linux", "/lib/ld-linux-aarch64.so.1") } else { ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2") };
    let mut a: Vec<String> = ["ld.lld", "--no-pie", "--image-base=0x400000", "--hash-style=gnu", "--build-id=none", "-z", "now", "-m", m, "--dynamic-linker", ld].map(String::from).to_vec();
    let how = dir.join(format!("script.{id}"));
    std::fs::write(&how, script()).map_err(fault)?;
    a.extend(["-T".into(), s(how.clone())]);
    a.extend(["-o".into(), s(out.clone()), s(dir.join("Scrt1.o")), s(jump.clone()), s(dir.join("rt.o")), "--as-needed".into()]);
    a.extend(crate::tools::LIBS.map(|l| s(dir.join(l))));
    a.push(s(dir.join("libcompiler_rt.a")));
    let r = super::back::link(&a, false);
    for f in [&jump, &how] { let _ = std::fs::remove_file(f); }
    r?;
    let mut b = std::fs::read(&out).map_err(fault)?;
    let mut names = String::new();
    let (at, each, count) = (n64(&b, 40) as usize, n16(&b, 58), n16(&b, 60));
    for i in 0..count {
        let h = at + i * each;
        if n32(&b, h + 4) != 2 { continue }
        let (from, size, text) = (n64(&b, h + 24) as usize, n64(&b, h + 32) as usize, n64(&b, at + n32(&b, h + 40) * each + 24) as usize);
        for y in (from..from + size).step_by(24) {
            // What others can see, and is here.
            if b[y + 4] >> 4 == 0 || n16(&b, y + 6) == 0 { continue }
            let name = &b[text + n32(&b, y)..];
            let name = std::str::from_utf8(&name[..name.iter().position(|b| *b == 0).unwrap()]).unwrap();
            names += &format!("{name} {}\n", n64(&b, y + 8));
        }
    }
    // Only what is loaded stays.
    let end = loads(&b).iter().filter(|h| n64(&b, **h + 16) < FIXED).map(|h| n64(&b, h + 8) + n64(&b, h + 32)).max().unwrap();
    b.truncate(end as usize);
    set(&mut b, 40, 0);
    b[58..64].fill(0);
    std::fs::write(dir.join(format!("names.{id}")), names).map_err(fault)?;
    std::fs::write(&out, b).map_err(fault)?;
    std::fs::rename(dir.join(format!("names.{id}")), dir.join(concat!("names-", env!("III_MADE")))).and_then(|_| std::fs::rename(&out, dir.join(concat!("base-", env!("III_MADE"))))).map_err(fault)
}
/// The entries of what is loaded.
fn loads(b: &[u8]) -> Vec<usize> { (0..n16(b, 56)).map(|i| n64(b, 32) as usize + i * 56).filter(|h| n32(b, *h) == 1).collect() }

/// The whole program, or nothing when it takes something that the base has not: then the linker makes it.
#[cfg(llvm)]
pub fn program(p: &Program, arm: bool, code: &Code, dir: &Path) -> Result<Option<Vec<u8>>, String> {
    if !dir.join(concat!("base-", env!("III_MADE"))).exists() { base(dir, arm)? }
    let fault = |e: std::io::Error| format!("{}: {e}", dir.display());
    let (mut b, names) = (std::fs::read(dir.join(concat!("base-", env!("III_MADE")))).map_err(fault)?, std::fs::read_to_string(dir.join(concat!("names-", env!("III_MADE")))).map_err(fault)?);
    let names: HashMap<&str, u64> = names.lines().filter_map(|l| l.split_once(' ')).map(|(n, a)| (n, a.parse().unwrap())).collect();

    // Where everything is.
    let (mut fs, mut gs) = (vec![0u64; p.funs.len()], vec![0u64; p.globals.len()]);
    let mut at = CODE;
    for d in &code.all { at = at.next_multiple_of(d.align); fs[d.f as usize] = at; at += d.code.len() as u64 }
    let code_end = at;
    let outside = |n: &str| names.get(n).or_else(|| names.get(&*format!("iii.{n}"))).copied();
    for (i, f) in p.funs.iter().enumerate().filter(|(i, f)| code.funs[*i] && f.body.is_none()) { let Some(a) = outside(&f.name) else { if std::env::var_os("III_TIMES").is_some() { eprintln!("the base has no {}", f.name) } return Ok(None) }; fs[i] = a }
    let (Some(copy), Some(zero)) = (outside("memcpy"), outside("memset")) else { return Ok(None) };
    // What has a place that the runtime knows is first, and the list of the parts after the others of those.
    let mut fixed = vec![0u8; 24];
    let mut data: Vec<u8> = vec![];
    let mut later = vec![];
    let mut words = vec![];
    let mut order: Vec<usize> = (0..p.globals.len()).filter(|i| code.globals[*i]).collect();
    let known = |i: &usize| KNOWN.iter().find(|k| k.0 == p.globals[*i].name).map(|k| k.1);
    order.sort_by_key(|i| known(i).unwrap_or(u64::MAX));
    for i in order {
        let g = &p.globals[i];
        if !g.here {
            gs[i] = match &*g.name { "__start_iii_prog" => CODE, "__stop_iii_prog" => code_end, n => match names.get(n) { Some(a) => *a, None => { if std::env::var_os("III_TIMES").is_some() { eprintln!("the base has no {n}") } return Ok(None) } } };
            continue;
        }
        let (size, align) = (p.types.size(g.t) as usize, p.types.align(g.t).max(1) as usize);
        let still = g.fixed || g.text.is_some();
        if !still && g.init.iter().all(|(_, e)| matches!(e.k, X::Int(0))) { later.push((i, size, align)); continue }
        let (to, base) = if still { (&mut fixed, FIXED) } else { (&mut data, DATA) };
        let from = match known(&i) { Some(a) => (a - FIXED) as usize, None => to.len().next_multiple_of(align) };
        if let Some(t) = &g.text { to.resize(from, 0); to.extend(t); to.push(0) } else { to.resize(to.len().max(from + size), 0) }
        gs[i] = base + from as u64;
        for (o, e) in &g.init {
            let (x, n) = (from + *o as usize, p.types.size(e.t) as usize);
            match &e.k { X::Int(v) => to[x..x + n].copy_from_slice(&v.to_le_bytes()[..n]), X::F(v) => to[x..x + 8].copy_from_slice(&v.to_le_bytes()), _ => words.push((still, x, constant(e))) }
        }
    }
    let mut end = data.len();
    for (i, size, align) in later { end = end.next_multiple_of(align); gs[i] = DATA + end as u64; end += size }
    // Code that asks the loader for an address finds it in a word of the program's own.
    let mut slots: HashMap<(u32, u32), u64> = HashMap::new();
    let mut text = vec![0u8; (code_end - CODE) as usize];
    fixed.resize(fixed.len().next_multiple_of(8), 0);
    for d in &code.all {
        let here = fs[d.f as usize];
        let o = (here - CODE) as usize;
        text[o..o + d.code.len()].copy_from_slice(&d.code);
        for (offset, kind, space, index, addend) in &d.relocs {
            let to = match (space, *index) { (0, COPY) => copy, (0, ZERO) => zero, (0, i) => fs[i as usize], (_, i) => gs[i as usize] };
            let (from, x) = (here + offset, o + *offset as usize);
            let slot = |fixed: &mut Vec<u8>, slots: &mut HashMap<(u32, u32), u64>| *slots.entry((*space, *index)).or_insert_with(|| { fixed.extend(to.to_le_bytes()); FIXED + fixed.len() as u64 - 8 });
            let put = |text: &mut Vec<u8>, v: i64| -> Result<(), String> { let v = i32::try_from(v).map_err(|_| "a program of this size takes the linker".to_string())?; text[x..x + 4].copy_from_slice(&v.to_le_bytes()); Ok(()) };
            let bits = |text: &mut Vec<u8>, v: u32| { let w = n32(text, x) as u32 | v; text[x..x + 4].copy_from_slice(&w.to_le_bytes()) };
            let page = |to: u64| { let d = ((to & !0xfff) as i64 - (from & !0xfff) as i64) >> 12; ((d as u32 & 3) << 29) | ((d as u32 >> 2 & 0x7ffff) << 5) };
            let to_a = (to as i64 + addend) as u64;
            match kind {
                Reloc::X86PCRel4 | Reloc::X86CallPCRel4 | Reloc::X86CallPLTRel4 => put(&mut text, to_a as i64 - from as i64)?,
                Reloc::X86GOTPCRel4 => { let s = slot(&mut fixed, &mut slots); put(&mut text, s as i64 + addend - from as i64)? }
                Reloc::Abs8 => set(&mut text, x, to_a),
                Reloc::Arm64Call => bits(&mut text, ((to_a as i64 - from as i64) >> 2) as u32 & 0x3ff_ffff),
                Reloc::Aarch64AdrPrelPgHi21 => bits(&mut text, page(to_a)),
                Reloc::Aarch64AddAbsLo12Nc => bits(&mut text, (to_a as u32 & 0xfff) << 10),
                Reloc::Aarch64AdrGotPage21 => { let s = slot(&mut fixed, &mut slots); bits(&mut text, page(s)) }
                Reloc::Aarch64Ld64GotLo12Nc => { let s = slot(&mut fixed, &mut slots); bits(&mut text, (s as u32 & 0xfff) >> 3 << 10) }
                _ => return Ok(None),
            }
        }
    }
    if FIXED + fixed.len() as u64 > CODE || code_end > DATA { return Ok(None) }
    for (still, x, (fun, i)) in words { set(if still { &mut fixed } else { &mut data }, x, if fun { fs[i as usize] } else { gs[i as usize] }) }
    for (base, part, whole) in [(FIXED, &fixed, fixed.len()), (CODE, &text, text.len()), (DATA, &data, end)] {
        let Some(h) = loads(&b).into_iter().find(|h| n64(&b, h + 16) & !0xfff == base) else { return Err("the base has no room".into()) };
        b.resize(b.len().next_multiple_of(if arm { 0x10000 } else { 0x1000 }), 0);
        let from = b.len() as u64;
        b.extend(part);
        for (o, v) in [(8, from), (16, base), (24, base), (32, part.len() as u64), (40, whole as u64)] { set(&mut b, h + o, v) }
    }
    Ok(Some(b))
}
