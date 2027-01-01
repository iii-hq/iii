// The linker that comes with LLVM, behind one plain function.
#include "lld/Common/CommonLinkerContext.h"
#include "lld/Common/Driver.h"
#include "llvm/Support/raw_ostream.h"
#include <cstring>
#include <string>
LLD_HAS_DRIVER(elf)
LLD_HAS_DRIVER(macho)
/// Gives what went wrong, or nothing.
extern "C" char *iii_link(const char *const *args, size_t n, bool mac) {
  std::string said;
  llvm::raw_string_ostream to(said);
  llvm::ArrayRef<const char *> all(args, n);
  bool ok = mac ? lld::macho::link(all, to, to, false, false) : lld::elf::link(all, to, to, false, false);
  lld::CommonLinkerContext::destroy();
  return ok ? nullptr : strdup(said.c_str());
}
// The linker can also optimize for every processor that LLVM knows. iiic has no use for that, so the others stay out.
#define NO(T) void LLVMInitialize##T##TargetInfo() {} void LLVMInitialize##T##Target() {} void LLVMInitialize##T##TargetMC() {} void LLVMInitialize##T##AsmPrinter() {} void LLVMInitialize##T##AsmParser() {}
extern "C" { III_OTHERS }
// Programs have no compressed parts.
extern "C" {
int compress2(void *, unsigned long *, const void *, unsigned long, int) { return -2; }
int uncompress(void *, unsigned long *, const void *, unsigned long) { return -2; }
unsigned long compressBound(unsigned long n) { return n; }
unsigned long crc32(unsigned long, const void *, unsigned) { return 0; }
int deflateInit2_(void *, int, int, int, int, int, const char *, int) { return -2; }
int deflate(void *, int) { return -2; }
int deflateEnd(void *) { return -2; }
}
extern "C" unsigned long adler32(unsigned long, const void *, unsigned) { return 1; }
extern "C" unsigned long adler32_combine(unsigned long, unsigned long, long) { return 1; }
