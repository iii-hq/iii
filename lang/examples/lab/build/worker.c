// Written by iiic. Do not edit.
#ifdef __TINYC__
static void first_(void) { }
#elif defined(__APPLE__)
extern const char __start_iii_prog[] __asm("section$start$__TEXT$iii_prog"), __stop_iii_prog[] __asm("section$end$__TEXT$iii_prog");
#pragma clang section text="__TEXT,iii_prog,regular,pure_instructions"
#else
extern const char __start_iii_prog[], __stop_iii_prog[];
#pragma clang section text="iii_prog"
#endif
#include "rt.h"
#define TAKEN(l) ((int64_t *)(void *)(l).p)[-1]
typedef struct { Str *p; int64_t n, cap; } L_Str;
typedef struct R1 R1;
struct R1 { int64_t f_n; Str f_note; };
typedef struct { bool some; R1 v; } O_R1;
typedef struct R1 R1;
typedef struct { R1 *p; int64_t n, cap; } L_R1;
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v0; } u; };
typedef struct R11 R11;
struct R11 { Str f_sku; int64_t f_count; double f_price; };
typedef struct { bool some; R11 v; } O_R11;
typedef struct R10 R10;
struct R10 { Str f_sku; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R22 R22;
struct R22 { Str f_sku; int64_t f_count; double f_price; };
typedef struct R24 R24;
struct R24 { Str f_sku; int64_t f_qty; };
typedef struct E1 E1;
struct E1 { int32_t tag; union { char none; struct { Str a0; } v0; struct { Str a0; int64_t a1; } v1; } u; };
typedef struct R0 R0;
struct R0 { Str f_code; Str f_message; };
typedef struct R4 R4;
struct R4 { int64_t f_n; };
typedef struct R6 R6;
struct R6 { Str f_key; Str f_note; };
typedef struct R7 R7;
struct R7 { Str f_key; };
typedef struct R12 R12;
struct R12 { Str f_a; Str f_b; };
typedef struct R13 R13;
struct R13 { int64_t f_n; };
typedef struct R15 R15;
struct R15 { int64_t f_n; };
typedef struct R17 R17;
struct R17 { Str f_sku; };
typedef struct R18 R18;
struct R18 { int64_t f_turns; };
typedef struct R19 R19;
struct R19 { int64_t f_turns; };
typedef struct R20 R20;
struct R20 { int64_t f_turns; };
typedef struct R21 R21;
struct R21 { Str f_a; Str f_b; };
typedef struct R27 R27;
struct R27 { Str f_sku; };
typedef struct R28 R28;
struct R28 { Str f_sku; };
typedef struct R29 R29;
struct R29 { Str f_sku; };
static inline L_Str new_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Str){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Str(Ctx *c, L_Str *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Str m = new_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_note); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_note, at); }
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"n\":"); enc_Int(b, &v->f_n); put_lit(b, ",\"note\":"); enc_Str(b, &v->f_note); put_c(b, '}'); }
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R10(Buf *b, const R10 *v);
static void enc_R10(Buf *b, const R10 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_c(b, '}'); }
static bool dec_O_R11(In *in, O_R11 *v);
static bool dec_R11(In *in, R11 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R11(In *in, R11 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static bool dec_O_R11(In *in, O_R11 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R11(in, &v->v); }
static void enc_R24(Buf *b, const R24 *v);
static void enc_R24(Buf *b, const R24 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_c(b, '}'); }
static COLD bool error_1_0_1(Ctx *c, Reply r, E1 *v) { In in_ = {r.details.p, r.details.p + r.details.n, c->rg, NULL, 0}, *in = &in_; (void)in;
  if (str_eq(r.code, S("unknown_sku"))) { v->tag = 0; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->u.v0.a0)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
  if (str_eq(r.code, S("out_of_stock"))) { v->tag = 1; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->u.v1.a0)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "left", 4)) { if (!dec_Int(in, &v->u.v1.a1)) return bad(in, "`left`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`left` is missing"); return true; }
  return false;
}
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "note", 4)) { if (!dec_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`note` is missing"); return true; }
static bool dec_R7(In *in, R7 *v);
static bool dec_R7(In *in, R7 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`key` is missing"); return true; }
static void enc_Bool(Buf *b, const bool *v);
static void enc_Bool(Buf *b, const bool *v) { if (*v) put_lit(b, "true"); else put_lit(b, "false"); }
static void enc_L_Str(Buf *b, const L_Str *v);
static void enc_L_Str(Buf *b, const L_Str *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Str(b, &v->p[i]); } put_c(b, ']'); }
static bool dec_R12(In *in, R12 *v);
static bool dec_R12(In *in, R12 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "a", 1)) { if (!dec_Str(in, &v->f_a)) return bad(in, "`a`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "b", 1)) { if (!dec_Str(in, &v->f_b)) return bad(in, "`b`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`a` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`b` is missing"); return true; }
static bool dec_R13(In *in, R13 *v);
static bool dec_R13(In *in, R13 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R15(In *in, R15 *v);
static bool dec_R15(In *in, R15 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_O_Int(Buf *b, const O_Int *v);
static void enc_O_Int(Buf *b, const O_Int *v) { if (v->some) enc_Int(b, &v->v); else put_lit(b, "null"); }
static bool dec_R17(In *in, R17 *v);
static bool dec_R17(In *in, R17 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static bool dec_R18(In *in, R18 *v);
static bool dec_R18(In *in, R18 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "turns", 5)) { if (!dec_Int(in, &v->f_turns)) return bad(in, "`turns`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`turns` is missing"); return true; }
static bool dec_R19(In *in, R19 *v);
static bool dec_R19(In *in, R19 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "turns", 5)) { if (!dec_Int(in, &v->f_turns)) return bad(in, "`turns`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`turns` is missing"); return true; }
static bool dec_R20(In *in, R20 *v);
static bool dec_R20(In *in, R20 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "turns", 5)) { if (!dec_Int(in, &v->f_turns)) return bad(in, "`turns`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`turns` is missing"); return true; }
static bool dec_R21(In *in, R21 *v);
static bool dec_R21(In *in, R21 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "a", 1)) { if (!dec_Str(in, &v->f_a)) return bad(in, "`a`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "b", 1)) { if (!dec_Str(in, &v->f_b)) return bad(in, "`b`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`a` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`b` is missing"); return true; }
static bool dec_R27(In *in, R27 *v);
static bool dec_R27(In *in, R27 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static bool dec_R28(In *in, R28 *v);
static bool dec_R28(In *in, R28 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static bool dec_R29(In *in, R29 *v);
static bool dec_R29(In *in, R29 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static bool dec_R1(In *in, R1 *v);
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "note", 4)) { if (!dec_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`note` is missing"); return true; }
static Table table0; // Kept
static Table table1; // Open
static int64_t fn0(Ctx *c, int64_t v0);
static int64_t fn1(Ctx *c);
static int64_t fn2(Ctx *c, int64_t v0);
static int64_t fn3(Ctx *c);
static int64_t fn4(Ctx *c, Str v0, Str v1);
static bool fn5(Ctx *c, Str v0);
static L_Str fn6(Ctx *c);
static int64_t fn7(Ctx *c, int64_t v0);
static int64_t fn8(Ctx *c, Str v0, Str v1);
static Str fn9(Ctx *c, int64_t v0);
static int64_t fn10(Ctx *c, int64_t v0);
static int64_t fn11(Ctx *c, int64_t v0);
static O_Int fn12(Ctx *c);
static int64_t fn13(Ctx *c, Str v0);
static int64_t fn14(Ctx *c, int64_t v0);
static Str fn15(Ctx *c, int64_t v0);
static int64_t fn16(Ctx *c, int64_t v0);
static int64_t fn17(Ctx *c, Str v0, Str v1);
static char fn18(Ctx *c, const R22 *v0);
static int64_t fn19(Ctx *c, Str v0);
static Str fn20(Ctx *c, Str v0);
static int64_t fn21(Ctx *c, Str v0);
static int64_t fn22(Ctx *c);
static int64_t fn23(Ctx *c, bool v0);
typedef struct { O_R11 out; Str v0; } t21env;
static void t21f(Ctx *c, void *env_, int64_t i_) { t21env *env = env_; (void)i_; (void)env; Str v0 = env->v0; (void)v0;

R10 t22 = {.f_sku = v0};
Pending t23; { size_t t24 = call_begin(c, S("stock::get"), &t23);
enc_R10(&tx, &t22);
call_end(t24); }
Reply t25 = call_wait(c, t23);
if (UNLIKELY(!t25.ok)) {
reply_fail(c, t25); }
O_R11 t26; { In in = {t25.value.p, t25.value.p + t25.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t26))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
env->out = t26; return;
}
typedef struct { O_R11 out; Str v1; } t27env;
static void t27f(Ctx *c, void *env_, int64_t i_) { t27env *env = env_; (void)i_; (void)env; Str v1 = env->v1; (void)v1;

R10 t28 = {.f_sku = v1};
Pending t29; { size_t t30 = call_begin(c, S("stock::get"), &t29);
enc_R10(&tx, &t28);
call_end(t30); }
Reply t31 = call_wait(c, t29);
if (UNLIKELY(!t31.ok)) {
reply_fail(c, t31); }
O_R11 t32; { In in = {t31.value.p, t31.value.p + t31.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t32))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
env->out = t32; return;
}
typedef struct { int64_t out; int64_t v0; } t44env;
static void t44f(Ctx *c, void *env_, int64_t i_) { t44env *env = env_; (void)i_; (void)env; int64_t v0 = env->v0; (void)v0;

int64_t t45 = fn7(c, v0);
if (UNLIKELY(c->err)) { return; }
env->out = t45; return;
}
typedef struct { char out; int64_t v1; } t54env;
static void t54f(Ctx *c, void *env_, int64_t i_) { t54env *env = env_; (void)i_; (void)env; int64_t v1 = env->v1; (void)v1;

{ int64_t v = v1; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("closed"), at); }
env->out = 0; return;
}
typedef struct { O_R11 out; Str v0; } t61env;
static void t61f(Ctx *c, void *env_, int64_t i_) { t61env *env = env_; (void)i_; (void)env; Str v0 = env->v0; (void)v0;

R10 t62 = {.f_sku = v0};
Pending t63; { size_t t64 = call_begin(c, S("stock::get"), &t63);
enc_R10(&tx, &t62);
call_end(t64); }
Reply t65 = call_wait(c, t63);
if (UNLIKELY(!t65.ok)) {
reply_fail(c, t65); }
O_R11 t66; { In in = {t65.value.p, t65.value.p + t65.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t66))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
env->out = t66; return;
}
typedef struct { char out; R11 v1; } t130env;
static void t130f(Ctx *c, void *env_, int64_t i_) { t130env *env = env_; (void)i_; (void)env; R11 v1 = env->v1; (void)v1;

R22 t131 = {.f_sku = v1.f_sku, .f_count = v1.f_count, .f_price = v1.f_price};
fn18(c, &t131);
env->out = 0; return;
}
typedef struct { char out; R11 v2; } t133env;
static void t133f(Ctx *c, void *env_, int64_t i_) { t133env *env = env_; (void)i_; (void)env; R11 v2 = env->v2; (void)v2;

double t134 = (v2.f_price * 100.0);
int64_t t136 = f_to_i(c, t134, 115);
{ int64_t v = t136; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("price"), at); }
env->out = 0; return;
}
typedef struct { char out; } t146env;
static void t146f(Ctx *c, void *env_, int64_t i_) { t146env *env = env_; (void)i_; (void)env; 
E0 t147; t147.tag = 0; t147.u.v0.a0 = 1LL;
E0 *t147e = alloc(c, sizeof *t147e); *t147e = t147; c->err = 1; c->errv = t147e; { return; }
}
typedef struct { char out; int64_t v1; R11 v2; } t154env;
static void t154f(Ctx *c, void *env_, int64_t i_) { t154env *env = env_; (void)i_; (void)env; int64_t v1 = env->v1; (void)v1;
R11 v2 = env->v2; (void)v2;

R10 t155 = {.f_sku = v2.f_sku};
Pending t156; { size_t t157 = call_begin(c, S("stock::get"), &t156);
enc_R10(&tx, &t155);
call_end(t157); }
Reply t158 = call_wait(c, t156);
if (UNLIKELY(!t158.ok)) {
reply_fail(c, t158); }
O_R11 t159; { In in = {t158.value.p, t158.value.p + t158.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t159))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t159);
O_Int t160; { int64_t *at = table_get((&table1), S("total")); t160.some = at != NULL; if (at) t160.v = *at; }
int64_t t161 = 0LL;
int64_t t163 = i_add(c, i_add(c, (t160.some ? t160.v : t161), v1, 132), v2.f_count, 132);
{ int64_t v = t163; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("total"), at); }
env->out = 0; return;
}
static bool t154load(In *in, void *env) { return dec_R11(in, &((t154env *)env)->v2); }
typedef struct { int64_t out; } t180env;
static void t180f(Ctx *c, void *env_, int64_t i_) { t180env *env = env_; (void)i_; (void)env; 
int64_t t181 = fn0(c, 0LL);
env->out = t181; return;
}
typedef struct { char out; } t184env;
static void t184f(Ctx *c, void *env_, int64_t i_) { t184env *env = env_; (void)i_; (void)env; 
{ int64_t v = 0LL; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("open"), at); }
env->out = 0; return;
}
typedef struct { char out; } t188env;
static void t188f(Ctx *c, void *env_, int64_t i_) { t188env *env = env_; (void)i_; (void)env; 
int64_t t189 = 50LL;
nap(c, t189);
O_Int t191; { int64_t *at = table_get((&table1), S("open")); t191.some = at != NULL; if (at) t191.v = *at; }
int64_t t192 = 9LL;
int64_t t194 = (t191.some ? t191.v : t192);
{ int64_t v = t194; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("seen"), at); }
env->out = 0; return;
}
typedef struct { int64_t out; } t196env;
static void t196f(Ctx *c, void *env_, int64_t i_) { t196env *env = env_; (void)i_; (void)env; 
int64_t t197 = fn7(c, 3LL);
if (UNLIKELY(c->err)) { return; }
env->out = t197; return;
}

// deep
static int64_t fn0(Ctx *c, int64_t v0) {
(void)v0;
int64_t t1 = i_add(c, v0, 1LL, 9);
int64_t t2 = fn0(c, t1);
return i_add(c, 1LL, t2, 9);
NEVER(int64_t);
}
// sink
static int64_t fn1(Ctx *c) {
int64_t t3 = fn0(c, 0LL);
return t3;
NEVER(int64_t);
}
// spin
static int64_t fn2(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = v0; (void)v1;
for (;;) {
if (!((v1 >= 0LL))) break;
v1 = i_rem(c, i_add(c, v1, 1LL, 17), 1000LL, 17);
}
return v1;
NEVER(int64_t);
}
// hog
static int64_t fn3(Ctx *c) {
L_Str t4 = new_L_Str(c, 1);
t4.n = TAKEN(t4) = 0;
L_Str v0 = t4; (void)v0;
for (;;) {
if (!(true)) break;
scratch.n = 0;
put_lit(&scratch, "some text that takes place ");
enc_Int(&scratch, &v0.n);
Str t6 = str_of_buf(c, scratch.p, scratch.n);
push_L_Str(c, &v0, t6);
}
NEVER(int64_t);
}
// keep
static int64_t fn4(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
Mark t7 = *c->rg;
O_R1 t8; { R1 *at = table_get((&table0), v0); t8.some = at != NULL; if (at) t8.v = *at; }
R1 t9 = {.f_n = 0LL, .f_note = v1};
R1 t11 = (t8.some ? t8.v : t9);
int64_t v2 = i_add(c, t11.f_n, 1LL, 29); (void)v2;
region_reset(c->rg, &t7);
Mark t12 = *c->rg;
R1 t13 = {.f_n = v2, .f_note = v1};
{ R1 v = t13; scratch.n = 0; enc_R1(&scratch, &v); table_note(&table0, v0, &scratch); R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), v0, at); }
region_reset(c->rg, &t12);
return v2;
NEVER(int64_t);
}
// forget
static bool fn5(Ctx *c, Str v0) {
(void)v0;
Str t15k = v0; bool t15 = table_delete((&table0), t15k); if (t15) table_note(&table0, t15k, NULL);
return t15;
NEVER(bool);
}
// kept
static L_Str fn6(Ctx *c) {
int64_t t16n; Entry **t16e = table_all(c, (&table0), &t16n); L_R1 t16 = new_L_R1(c, t16n + 1); for (int64_t i = 0; i < t16n; i++) t16.p[i] = *(R1 *)t16e[i]->value; t16.n = TAKEN(t16) = t16n;
L_Str t17 = new_L_Str(c, t16.n + 1);
for (int64_t t18 = 0; t18 < t16.n; t18++) {
R1 v0 = t16.p[t18]; (void)v0;
scratch.n = 0;
put_raw(&scratch, v0.f_note.p, (size_t)v0.f_note.n);
put_lit(&scratch, " ");
enc_Int(&scratch, &v0.f_n);
Str t19 = str_of_buf(c, scratch.p, scratch.n);
t17.p[t17.n] = t19; t17.n++; } TAKEN(t17) = t17.n;
return t17;
NEVER(L_Str);
}
// half
static int64_t fn7(Ctx *c, int64_t v0) {
(void)v0;
if ((i_rem(c, v0, 2LL, 39) == 1LL)) {
E0 t20; t20.tag = 0; t20.u.v0.a0 = v0;
E0 *t20e = alloc(c, sizeof *t20e); *t20e = t20; c->err = 1; c->errv = t20e; { int64_t x_ = {0}; return x_; }
}
return i_div(c, v0, 2LL, 40);
NEVER(int64_t);
}
// both
static int64_t fn8(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
t21env *t21e = alloc(c, sizeof *t21e); *t21e = (t21env){.out = {0}, .v0 = v0}; Task *t21 = task_start(c, t21f, t21e);
Task * v2 = t21; (void)v2;
t27env *t27e = alloc(c, sizeof *t27e); *t27e = (t27env){.out = {0}, .v1 = v1}; Task *t27 = task_start(c, t27f, t27e);
Task * v3 = t27; (void)v3;
O_R11 t33 = *(O_R11 *)task_join(c, v2);
R11 t34 = {.f_sku = v0, .f_count = 0LL, .f_price = 0.0};
R11 t36 = (t33.some ? t33.v : t34);
O_R11 t37 = *(O_R11 *)task_join(c, v3);
R11 t38 = {.f_sku = v1, .f_count = 0LL, .f_price = 0.0};
R11 t40 = (t37.some ? t37.v : t38);
return i_add(c, t36.f_count, t40.f_count, 47);
NEVER(int64_t);
}
// halves
static Str fn9(Ctx *c, int64_t v0) {
(void)v0;
Mark t41 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "half of ");
enc_Int(&scratch, &v0);
Str t42 = str_of_buf(c, scratch.p, scratch.n);
console((const char *)t42.p, (size_t)t42.n); if (!t42.n || t42.p[t42.n - 1] != '\n') console("\n", 1);
region_reset(c->rg, &t41);
t44env *t44e = alloc(c, sizeof *t44e); *t44e = (t44env){.out = {0}, .v0 = v0}; Task *t44 = task_start(c, t44f, t44e);
Task * v1 = t44; (void)v1;
int64_t t46 = *(int64_t *)task_join(c, v1);
int64_t t47x = t46; int32_t t47 = c->err; void *t47v = c->errv; c->err = 0; (void)t47v;
Str t48;
if (!t47) { int64_t v2 = t47x; (void)v2; 
scratch.n = 0;
put_lit(&scratch, "half is ");
enc_Int(&scratch, &v2);
Str t50 = str_of_buf(c, scratch.p, scratch.n);
t48 = t50;
goto L49;
}
E0 t51; if (t47 == 1) t51 = *(E0 *)t47v;
if (t47 == 1 && t51.tag == 0) { int64_t v3 = t51.u.v0.a0; (void)v3; 
scratch.n = 0;
enc_Int(&scratch, &v3);
put_lit(&scratch, " is odd");
Str t52 = str_of_buf(c, scratch.p, scratch.n);
t48 = t52;
goto L49;
}
__builtin_unreachable();
L49:;
return t48;
NEVER(Str);
}
static int64_t fn10_in(Ctx *c, int64_t v0);
static int64_t fn10(Ctx *c, int64_t v0) { Clean *was = c->clean; int64_t r = fn10_in(c, v0); clean_to(c, was); return r; }
// with
static int64_t fn10_in(Ctx *c, int64_t v0) {
(void)v0;
int64_t t53 = fn11(c, v0);
int64_t v1 = t53; (void)v1;
t54env *t54e = alloc(c, sizeof *t54e); *t54e = (t54env){.out = {0}, .v1 = v1}; clean_later(c, t54f, t54e);
Mark t56 = *c->rg;
{ int64_t v = v1; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("open"), at); }
region_reset(c->rg, &t56);
int64_t t58 = fn7(c, v1);
if (UNLIKELY(c->err)) { int64_t x_ = {0}; return x_; }
return t58;
NEVER(int64_t);
}
// open
static int64_t fn11(Ctx *c, int64_t v0) {
(void)v0;
return v0;
NEVER(int64_t);
}
// closed
static O_Int fn12(Ctx *c) {
O_Int t59; { int64_t *at = table_get((&table1), S("closed")); t59.some = at != NULL; if (at) t59.v = *at; }
return t59;
NEVER(O_Int);
}
// sure
static int64_t fn13(Ctx *c, Str v0) {
(void)v0;
int64_t t60 = 3LL;
t61env t61e = {.out = {0}, .v0 = v0}; again_until(c, t60, t61f, &t61e); if (UNLIKELY(c->err)) { int64_t x_ = {0}; return x_; }
R11 t67 = {.f_sku = v0, .f_count = 0LL, .f_price = 0.0};
R11 t69 = (t61e.out.some ? t61e.out.v : t67);
return t69.f_count;
NEVER(int64_t);
}
// long
static int64_t fn14(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t70 = c->rg;
for (int64_t t71 = 0LL, t72 = v0; t71 < t72; t71++) { int64_t v2 = t71; (void)v2;

step(c, t70);
scratch.n = 0;
put_lit(&scratch, "sku ");
enc_Int(&scratch, &v2);
Str t73 = str_of_buf(c, scratch.p, scratch.n);
R10 t74 = {.f_sku = t73};
Pending t75; { size_t t76 = call_begin(c, S("stock::get"), &t75);
enc_R10(&tx, &t74);
call_end(t76); }
Reply t77 = call_wait(c, t75);
if (UNLIKELY(!t77.ok)) {
reply_fail(c, t77); }
O_R11 t78; { In in = {t77.value.p, t77.value.p + t77.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t78))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R11 t79 = {.f_sku = S("none"), .f_count = 1LL, .f_price = 0.0};
R11 v3 = (t78.some ? t78.v : t79); (void)v3;
L_Str t81 = new_L_Str(c, 1);
t81.n = TAKEN(t81) = 0;
L_Str v4 = t81; (void)v4;
for (int64_t t82 = 0LL, t83 = 1000LL; t82 < t83; t82++) { int64_t v5 = t82; (void)v5;

scratch.n = 0;
put_raw(&scratch, v3.f_sku.p, (size_t)v3.f_sku.n);
put_lit(&scratch, " and ");
enc_Int(&scratch, &v5);
put_lit(&scratch, ", which is one of very many that are not of any use here");
Str t84 = str_of_buf(c, scratch.p, scratch.n);
push_L_Str(c, &v4, t84);
}
v1 = i_sub(c, i_add(c, i_add(c, v1, v3.f_count, 79), v4.n, 79), 1000LL, 79);
}
step_end(c, t70);
return v1;
NEVER(int64_t);
}
// find
static Str fn15(Ctx *c, int64_t v0) {
(void)v0;
Region *t86 = c->rg;
for (int64_t t87 = 0LL, t88 = v0; t87 < t88; t87++) { int64_t v1 = t87; (void)v1;

step(c, t86);
scratch.n = 0;
put_lit(&scratch, "sku ");
enc_Int(&scratch, &v1);
Str t89 = str_of_buf(c, scratch.p, scratch.n);
R10 t90 = {.f_sku = t89};
Pending t91; { size_t t92 = call_begin(c, S("stock::get"), &t91);
enc_R10(&tx, &t90);
call_end(t92); }
Reply t93 = call_wait(c, t91);
if (UNLIKELY(!t93.ok)) {
reply_fail(c, t93); }
O_R11 t94; { In in = {t93.value.p, t93.value.p + t93.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t94))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t94);
scratch.n = 0;
put_lit(&scratch, "turn ");
enc_Int(&scratch, &v1);
Str t95 = str_of_buf(c, scratch.p, scratch.n);
Str v2 = t95; (void)v2;
if ((v1 == 40LL)) {
step_keep(c, t86); 
return v2;
}
}
step_end(c, t86);
return S("none");
NEVER(Str);
}
// out_of
static int64_t fn16(Ctx *c, int64_t v0) {
(void)v0;
Region *t96 = c->rg;
for (int64_t t97 = 0LL, t98 = v0; t97 < t98; t97++) { int64_t v1 = t97; (void)v1;

step(c, t96);
scratch.n = 0;
put_lit(&scratch, "sku ");
enc_Int(&scratch, &v1);
Str t99 = str_of_buf(c, scratch.p, scratch.n);
R10 t100 = {.f_sku = t99};
Pending t101; { size_t t102 = call_begin(c, S("stock::get"), &t101);
enc_R10(&tx, &t100);
call_end(t102); }
Reply t103 = call_wait(c, t101);
if (UNLIKELY(!t103.ok)) {
reply_fail(c, t103); }
O_R11 t104; { In in = {t103.value.p, t103.value.p + t103.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t104))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t104);
if ((v1 == 41LL)) {
E0 t105; t105.tag = 0; t105.u.v0.a0 = v1;
E0 *t105e = alloc(c, sizeof *t105e); *t105e = t105; c->err = 1; c->errv = t105e; { step_keep(c, t96); int64_t x_ = {0}; return x_; }
}
}
step_end(c, t96);
return 0LL;
NEVER(int64_t);
}
// slowly
static int64_t fn17(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
R10 t106 = {.f_sku = v0};
Pending t107; { size_t t108 = call_begin(c, S("stock::get"), &t107);
enc_R10(&tx, &t106);
call_end(t108); }
Reply t109 = call_wait(c, t107);
if (UNLIKELY(!t109.ok)) {
reply_fail(c, t109); }
O_R11 t110; { In in = {t109.value.p, t109.value.p + t109.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t110))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R11 v2 = t110; (void)v2;
R10 t111 = {.f_sku = v1};
Pending t112; { size_t t113 = call_begin(c, S("stock::get"), &t112);
enc_R10(&tx, &t111);
call_end(t113); }
Reply t114 = call_wait(c, t112);
if (UNLIKELY(!t114.ok)) {
reply_fail(c, t114); }
O_R11 t115; { In in = {t114.value.p, t114.value.p + t114.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R11(&in, &t115))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R11 v3 = t115; (void)v3;
R11 t116 = {.f_sku = v0, .f_count = 0LL, .f_price = 0.0};
R11 t118 = (v2.some ? v2.v : t116);
R11 t119 = {.f_sku = v1, .f_count = 0LL, .f_price = 0.0};
R11 t121 = (v3.some ? v3.v : t119);
return i_add(c, t118.f_count, t121.f_count, 107);
NEVER(int64_t);
}
// told
static char fn18(Ctx *c, const R22 *v0) {
(void)v0;
Mark t122 = *c->rg;
{ int64_t v = (*v0).f_count; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("told"), at); }
region_reset(c->rg, &t122);
return 0;
}
// take
static int64_t fn19(Ctx *c, Str v0) {
(void)v0;
R24 t124 = {.f_sku = v0, .f_qty = 1LL};
Pending t125; { size_t t126 = call_begin(c, S("stock::reserve"), &t125);
enc_R24(&tx, &t124);
call_end(t126); }
Reply t127 = call_wait(c, t125);
if (UNLIKELY(!t127.ok)) {
E1 *x = alloc(c, sizeof *x); if (error_1_0_1(c, t127, x)) { c->err = 2; c->errv = x; { int64_t x_ = {0}; return x_; } }
reply_fail(c, t127); }
R11 t128; { In in = {t127.value.p, t127.value.p + t127.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &t128))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R11 t129 = t128; if (LIKELY(!c->err)) {
{ R11 v1 = t129; (void)v1;
t130env *t130e = alloc(c, sizeof *t130e); *t130e = (t130env){.out = {0}, .v1 = v1}; task_quiet(task_start(c, t130f, t130e)); }
}
R11 t132 = t129; if (LIKELY(!c->err)) {
{ R11 v2 = t132; (void)v2;
t133env *t133e = alloc(c, sizeof *t133e); *t133e = (t133env){.out = {0}, .v2 = v2}; task_quiet(task_start(c, t133f, t133e)); }
}
int64_t t138;
if (1) { R11 v3 = t132; (void)v3; 
t138 = v3.f_count;
goto L139;
}
__builtin_unreachable();
L139:;
int64_t v4 = t138; (void)v4;
return v4;
NEVER(int64_t);
}
// take_or
static Str fn20(Ctx *c, Str v0) {
(void)v0;
R24 t140 = {.f_sku = v0, .f_qty = 1LL};
Pending t141; { size_t t142 = call_begin(c, S("stock::reserve"), &t141);
enc_R24(&tx, &t140);
call_end(t142); }
Reply t143 = call_wait(c, t141);
R11 t144; memset(&t144, 0, sizeof t144); if (t143.ok) {
R11 t145; { In in = {t143.value.p, t143.value.p + t143.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &t145))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
t144 = t145;
{ R11 v1 = t144; (void)v1;
t146env *t146e = alloc(c, sizeof *t146e); *t146e = (t146env){.out = {0}}; task_quiet(task_start(c, t146f, t146e)); }
}
Str t148;
if (t143.ok) { R11 v2 = t144; (void)v2; 
scratch.n = 0;
put_lit(&scratch, "left ");
enc_Int(&scratch, &v2.f_count);
Str t150 = str_of_buf(c, scratch.p, scratch.n);
t148 = t150;
goto L149;
}
if (!(t143.ok)) { R0 v3 = {t143.code, t143.msg}; (void)v3;
scratch.n = 0;
put_lit(&scratch, "no: ");
put_raw(&scratch, v3.f_code.p, (size_t)v3.f_code.n);
Str t151 = str_of_buf(c, scratch.p, scratch.n);
t148 = t151;
goto L149;
}
reply_fail(c, t143);
L149:;
return t148;
NEVER(Str);
}
static int64_t fn21_in(Ctx *c, Str v0);
static int64_t fn21(Ctx *c, Str v0) { Clean *was = c->clean; int64_t r = fn21_in(c, v0); clean_to(c, was); return r; }
// seen_while
static int64_t fn21_in(Ctx *c, Str v0) {
(void)v0;
Mark t152 = *c->rg;
{ int64_t v = 0LL; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("total"), at); }
region_reset(c->rg, &t152);
int64_t v1 = 100LL; (void)v1;
{ R11 v2 = {0}; (void)v2;
t154env *t154e = alloc(c, sizeof *t154e); *t154e = (t154env){.out = {0}, .v1 = v1, .v2 = v2}; watch_start(c, "stock::reserve", t154f, t154load, t154e, sizeof *t154e, NULL); }
R24 t165 = {.f_sku = v0, .f_qty = 1LL};
Pending t166; { size_t t167 = call_begin(c, S("stock::reserve"), &t166);
enc_R24(&tx, &t165);
call_end(t167); }
Reply t168 = call_wait(c, t166);
if (UNLIKELY(!t168.ok)) {
E1 *x = alloc(c, sizeof *x); if (error_1_0_1(c, t168, x)) { c->err = 2; c->errv = x; { int64_t x_ = {0}; return x_; } }
reply_fail(c, t168); }
R11 t169; { In in = {t168.value.p, t168.value.p + t168.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &t169))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t169);
R24 t170 = {.f_sku = v0, .f_qty = 1LL};
Pending t171; { size_t t172 = call_begin(c, S("stock::reserve"), &t171);
enc_R24(&tx, &t170);
call_end(t172); }
Reply t173 = call_wait(c, t171);
if (UNLIKELY(!t173.ok)) {
E1 *x = alloc(c, sizeof *x); if (error_1_0_1(c, t173, x)) { c->err = 2; c->errv = x; { int64_t x_ = {0}; return x_; } }
reply_fail(c, t173); }
R11 t174; { In in = {t173.value.p, t173.value.p + t173.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &t174))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t174);
int64_t t175 = 200LL;
nap(c, t175);
O_Int t177; { int64_t *at = table_get((&table1), S("total")); t177.some = at != NULL; if (at) t177.v = *at; }
int64_t t178 = 0LL;
return (t177.some ? t177.v : t178);
NEVER(int64_t);
}
// sink_beside
static int64_t fn22(Ctx *c) {
t180env *t180e = alloc(c, sizeof *t180e); *t180e = (t180env){.out = {0}}; Task *t180 = task_start(c, t180f, t180e);
Task * v0 = t180; (void)v0;
int64_t t182 = *(int64_t *)task_join(c, v0);
return t182;
NEVER(int64_t);
}
static int64_t fn23_in(Ctx *c, bool v0);
static int64_t fn23(Ctx *c, bool v0) { Clean *was = c->clean; int64_t r = fn23_in(c, v0); clean_to(c, was); return r; }
// runs
static int64_t fn23_in(Ctx *c, bool v0) {
(void)v0;
int64_t t183 = fn11(c, 1LL);
int64_t v1 = t183; (void)v1;
t184env *t184e = alloc(c, sizeof *t184e); *t184e = (t184env){.out = {0}}; clean_later(c, t184f, t184e);
Mark t186 = *c->rg;
{ int64_t v = v1; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("open"), at); }
region_reset(c->rg, &t186);
t188env *t188e = alloc(c, sizeof *t188e); *t188e = (t188env){.out = {0}}; Task *t188 = task_start(c, t188f, t188e);
(void)(t188);
if (v0) {
t196env *t196e = alloc(c, sizeof *t196e); *t196e = (t196env){.out = {0}}; Task *t196 = task_start(c, t196f, t196e);
Task * v2 = t196; (void)v2;
int64_t t198 = *(int64_t *)task_join(c, v2);
if (UNLIKELY(c->err)) { int64_t x_ = {0}; return x_; }
(void)(t198);
}
return v1;
NEVER(int64_t);
}

static void run1(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn1(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn2(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn3(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run4(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn4(c, a.f_key, a.f_note); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R7 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R7(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  bool r = fn5(c, a.f_key); if (LIKELY(!c->err)) { out->n = 0; enc_Bool(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  (void)data;
  L_Str r = fn6(c); if (LIKELY(!c->err)) { out->n = 0; enc_L_Str(out, &r); }
}
static void run8(Ctx *c, Str data, Buf *out) {
  R12 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R12(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn8(c, a.f_a, a.f_b); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run9(Ctx *c, Str data, Buf *out) {
  R13 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R13(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn9(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run10(Ctx *c, Str data, Buf *out) {
  R15 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R15(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn10(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run12(Ctx *c, Str data, Buf *out) {
  (void)data;
  O_Int r = fn12(c); if (LIKELY(!c->err)) { out->n = 0; enc_O_Int(out, &r); }
}
static void run13(Ctx *c, Str data, Buf *out) {
  R17 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R17(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn13(c, a.f_sku); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run14(Ctx *c, Str data, Buf *out) {
  R18 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R18(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn14(c, a.f_turns); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run15(Ctx *c, Str data, Buf *out) {
  R19 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R19(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn15(c, a.f_turns); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run16(Ctx *c, Str data, Buf *out) {
  R20 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R20(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn16(c, a.f_turns); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run17(Ctx *c, Str data, Buf *out) {
  R21 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R21(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn17(c, a.f_a, a.f_b); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run19(Ctx *c, Str data, Buf *out) {
  R27 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R27(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn19(c, a.f_sku); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run20(Ctx *c, Str data, Buf *out) {
  R28 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R28(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn20(c, a.f_sku); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run21(Ctx *c, Str data, Buf *out) {
  R29 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R29(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn21(c, a.f_sku); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run22(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn22(c); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };
static bool load0(Ctx *c, Str key, Str text) { R1 v; In in = {text.p, text.p + text.n, c->rg, NULL, 0}; if (!dec_R1(&in, &v)) return false; R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set(&table0, key, at); return true; }
static void load_(Ctx *c) {
  table_open(c, &table0, env_or("LAB_FILE", "/tmp/iii-lab/kept.log"), load0);
}

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"odd\",\"message\":\"Odd\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"n\":"); enc_Int(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  case 2: { const E1 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"unknown_sku\",\"message\":\"UnknownSku\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"out_of_stock\",\"message\":\"OutOfStock\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v1.a0); put_lit(b, ",\"left\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"lab::sink", "{\"type\":\"registerfunction\",\"id\":\"lab::sink\",\"description\":\"Calls itself without end\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"sink input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, true, NULL},
  {"lab::spin", "{\"type\":\"registerfunction\",\"id\":\"lab::spin\",\"description\":\"Never ends\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"spin input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, false, false, true, NULL},
  {"lab::hog", "{\"type\":\"registerfunction\",\"id\":\"lab::hog\",\"description\":\"Takes all the memory that there is\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"hog input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, false, false, true, NULL},
  {"lab::keep", "{\"type\":\"registerfunction\",\"id\":\"lab::keep\",\"description\":\"Keeps a note on the disk\",\"request_format\":{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"}},\"required\":[\"key\",\"note\"],\"title\":\"keep input\",\"x-iii-args\":[\"key\",\"note\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"lab:Kept\",\"place\":{\"env\":\"LAB_FILE\",\"default\":\"/tmp/iii-lab/kept.log\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"lab:Kept\",\"place\":{\"env\":\"LAB_FILE\",\"default\":\"/tmp/iii-lab/kept.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run4, false, false, false, NULL},
  {"lab::forget", "{\"type\":\"registerfunction\",\"id\":\"lab::forget\",\"description\":\"Forgets it\",\"request_format\":{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"}},\"required\":[\"key\"],\"title\":\"forget input\",\"x-iii-args\":[\"key\"]},\"response_format\":{\"type\":\"boolean\"},\"effects\":{\"list\":[{\"kind\":\"delete\",\"name\":\"lab:Kept\",\"place\":{\"env\":\"LAB_FILE\",\"default\":\"/tmp/iii-lab/kept.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run5, false, false, false, NULL},
  {"lab::kept", "{\"type\":\"registerfunction\",\"id\":\"lab::kept\",\"description\":\"All of them\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"kept input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"lab:Kept\",\"place\":{\"env\":\"LAB_FILE\",\"default\":\"/tmp/iii-lab/kept.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, false, false, false, NULL},
  {"lab::both", "{\"type\":\"registerfunction\",\"id\":\"lab::both\",\"description\":\"Two shelves at once\",\"request_format\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"string\"},\"b\":{\"type\":\"string\"}},\"required\":[\"a\",\"b\"],\"title\":\"both input\",\"x-iii-args\":[\"a\",\"b\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run8, true, false, true, NULL},
  {"lab::halves", "{\"type\":\"registerfunction\",\"id\":\"lab::halves\",\"description\":\"A task that throws\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"halves input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"lab:stdout\",\"place\":{\"file\":\"/dev/stdout\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run9, true, false, true, NULL},
  {"lab::with", "{\"type\":\"registerfunction\",\"id\":\"lab::with\",\"description\":\"Opens and closes, however it ends\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"with input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"lab:Open\",\"place\":{\"memory\":\"Open\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"odd\",\"payload\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"]}}]}}", run10, true, false, false, NULL},
  {"lab::closed", "{\"type\":\"registerfunction\",\"id\":\"lab::closed\",\"description\":\"What was closed\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"closed input\",\"x-iii-args\":[]},\"response_format\":{\"type\":[\"integer\",\"null\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"lab:Open\",\"place\":{\"memory\":\"Open\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run12, false, false, false, NULL},
  {"lab::sure", "{\"type\":\"registerfunction\",\"id\":\"lab::sure\",\"description\":\"Reads until it gets an answer\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"sure input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run13, true, false, true, NULL},
  {"lab::long", "{\"type\":\"registerfunction\",\"id\":\"lab::long\",\"description\":\"Reads for a long time, and each turn makes 100 KB of text\",\"request_format\":{\"type\":\"object\",\"properties\":{\"turns\":{\"type\":\"integer\"}},\"required\":[\"turns\"],\"title\":\"long input\",\"x-iii-args\":[\"turns\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run14, true, false, true, NULL},
  {"lab::find", "{\"type\":\"registerfunction\",\"id\":\"lab::find\",\"description\":\"What a turn made is there after the loop\",\"request_format\":{\"type\":\"object\",\"properties\":{\"turns\":{\"type\":\"integer\"}},\"required\":[\"turns\"],\"title\":\"find input\",\"x-iii-args\":[\"turns\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run15, true, false, true, NULL},
  {"lab::out_of", "{\"type\":\"registerfunction\",\"id\":\"lab::out_of\",\"description\":\"And what it threw\",\"request_format\":{\"type\":\"object\",\"properties\":{\"turns\":{\"type\":\"integer\"}},\"required\":[\"turns\"],\"title\":\"out_of input\",\"x-iii-args\":[\"turns\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"odd\",\"payload\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"]}}]}}", run16, true, false, true, NULL},
  {"lab::slowly", "{\"type\":\"registerfunction\",\"id\":\"lab::slowly\",\"description\":\"Reads one after the other\",\"request_format\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"string\"},\"b\":{\"type\":\"string\"}},\"required\":[\"a\",\"b\"],\"title\":\"slowly input\",\"x-iii-args\":[\"a\",\"b\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run17, true, false, true, NULL},
  {"lab::take", "{\"type\":\"registerfunction\",\"id\":\"lab::take\",\"description\":\"Observers of one call\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"take input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"write\",\"name\":\"lab:Open\",\"place\":{\"memory\":\"Open\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"unknown_sku\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"]}},{\"code\":\"out_of_stock\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"left\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"left\"]}}]}}", run19, true, false, false, NULL},
  {"lab::take_or", "{\"type\":\"registerfunction\",\"id\":\"lab::take_or\",\"description\":\"And what the call throws is still the caller's\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"take_or input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run20, true, false, true, NULL},
  {"lab::seen_while", "{\"type\":\"registerfunction\",\"id\":\"lab::seen_while\",\"description\":\"Every reservation that happens while this works, whoever makes it\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"seen_while input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"lab:Open\",\"place\":{\"memory\":\"Open\"},\"evidence\":\"in code\"},{\"kind\":\"observe\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}},{\"kind\":\"read\",\"name\":\"lab:Open\",\"place\":{\"memory\":\"Open\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"unknown_sku\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"]}},{\"code\":\"out_of_stock\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"left\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"left\"]}}]}}", run21, true, false, false, NULL},
  {"lab::sink_beside", "{\"type\":\"registerfunction\",\"id\":\"lab::sink_beside\",\"description\":\"The same without end, in a task\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"sink_beside input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run22, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_lab = {"lab", functions, 19, observers, 0, write_error, load_, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_lab};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
