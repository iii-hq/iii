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
typedef struct R1 R1;
typedef struct { R1 *p; int64_t n, cap; } L_R1;
typedef struct { bool some; Str v; } O_Str;
typedef struct R1 R1;
struct R1 { Str f_name; L_R1 f_kids; O_Str f_note; };
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { double a0; } v1; struct { double a0; double a1; } v2; struct { int64_t a0; Str a1; } v3; } u; };
typedef struct E0 E0;
typedef struct { E0 *p; int64_t n, cap; } L_E0;
typedef struct { int64_t *p; int64_t n, cap; } L_Int;
typedef struct { L_Int *p; int64_t n, cap; } L_L_Int;
typedef struct R2 R2;
struct R2 { R1 f_tree; L_E0 f_shapes; Str f_raw; L_L_Int f_grid; };
typedef struct R6 R6;
struct R6 { int64_t f_nodes; double f_area; Str f_text; L_L_Int f_grid; Str f_longest; };
typedef struct { Str *p; int64_t n, cap; } L_Str;
typedef struct { double *p; int64_t n, cap; } L_Float;
typedef struct { bool some; R1 v; } O_R1;
typedef struct { L_Str *p; int64_t n, cap; } L_L_Str;
typedef struct R16 R16;
typedef struct { R16 *p; int64_t n, cap; } L_R16;
typedef struct R15 R15;
typedef struct { R15 *p; int64_t n, cap; } L_R15;
typedef struct R15 R15;
struct R15 { Str f_sku; int64_t f_left; };
typedef struct R16 R16;
struct R16 { L_R15 f_rows; int64_t f_low; double f_worth; };
typedef struct R14 R14;
struct R14 { L_Str f_skus; };
typedef struct R5 R5;
struct R5 { R2 f_all; };
typedef struct R8 R8;
struct R8 { R2 f_all; };
typedef struct R9 R9;
struct R9 { R1 f_tree; };
typedef struct R10 R10;
struct R10 { Str f_name; };
typedef struct R11 R11;
struct R11 { Str f_name; };
typedef struct R12 R12;
struct R12 { int64_t f_a; int64_t f_b; };
typedef struct R13 R13;
struct R13 { L_Int f_xs; int64_t f_i; };
typedef struct R17 R17;
struct R17 { L_L_Str f_groups; };
static size_t size_L_L_Int(const L_L_Int *v); static void move_L_L_Int(L_L_Int *v, char **at);
static size_t size_L_Int(const L_Int *v); static void move_L_Int(L_Int *v, char **at);
static size_t size_L_Int(const L_Int *v) { size_t s = 0; (void)v; s = 8 + (((size_t)v->n * sizeof(int64_t) + 7) & ~(size_t)7); return s; }
static void move_L_Int(L_Int *v, char **at) { (void)v; (void)at; *(int64_t *)(void *)*at = v->n; int64_t *p = (int64_t *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, (size_t)v->n * sizeof(int64_t)); v->p = p; v->cap = v->n; *at += 8 + (((size_t)v->n * sizeof(int64_t) + 7) & ~(size_t)7); }
static size_t size_L_L_Int(const L_L_Int *v) { size_t s = 0; (void)v; s = 8 + (((size_t)v->n * sizeof(L_Int) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) s += size_L_Int(&v->p[i]); return s; }
static void move_L_L_Int(L_L_Int *v, char **at) { (void)v; (void)at; *(int64_t *)(void *)*at = v->n; L_Int *p = (L_Int *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, (size_t)v->n * sizeof(L_Int)); v->p = p; v->cap = v->n; *at += 8 + (((size_t)v->n * sizeof(L_Int) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) move_L_Int(&v->p[i], at); }
static inline L_Str new_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Str){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Str(Ctx *c, L_Str *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Str m = new_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static inline L_Float new_L_Float(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(double)); *h = 0; return (L_Float){(double *)(h + 1), 0, cap}; }
static inline void push_L_Float(Ctx *c, L_Float *l, double v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Float m = new_L_Float(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(double) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(double)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_L_R1(const L_R1 *v); static void move_L_R1(L_R1 *v, char **at);
static size_t size_L_R1(const L_R1 *v) { size_t s = 0; (void)v; s = 8 + (((size_t)v->n * sizeof(R1) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) s += size_R1(&v->p[i]); return s; }
static void move_L_R1(L_R1 *v, char **at) { (void)v; (void)at; *(int64_t *)(void *)*at = v->n; R1 *p = (R1 *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, (size_t)v->n * sizeof(R1)); v->p = p; v->cap = v->n; *at += 8 + (((size_t)v->n * sizeof(R1) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) move_R1(&v->p[i], at); }
static size_t size_O_Str(const O_Str *v); static void move_O_Str(O_Str *v, char **at);
static size_t size_O_Str(const O_Str *v) { size_t s = 0; (void)v; if (v->some) s += size_Str(&v->v); return s; }
static void move_O_Str(O_Str *v, char **at) { (void)v; (void)at; if (v->some) move_Str(&v->v, at); }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_name); s += size_L_R1(&v->f_kids); s += size_O_Str(&v->f_note); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_name, at); move_L_R1(&v->f_kids, at); move_O_Str(&v->f_note, at); }
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static inline L_R16 new_L_R16(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R16)); *h = 0; return (L_R16){(R16 *)(h + 1), 0, cap}; }
static inline void push_L_R16(Ctx *c, L_R16 *l, R16 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R16 m = new_L_R16(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R16) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R16)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R14(Buf *b, const R14 *v);
static void enc_L_Str(Buf *b, const L_Str *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_L_Str(Buf *b, const L_Str *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Str(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R14(Buf *b, const R14 *v) {  put_lit(b, "{\"skus\":"); enc_L_Str(b, &v->f_skus); put_c(b, '}'); }
static bool dec_R16(In *in, R16 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_L_R15(In *in, L_R15 *v);
static bool dec_R15(In *in, R15 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_R15(In *in, R15 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "left", 4)) { if (!dec_Int(in, &v->f_left)) return bad(in, "`left`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`left` is missing"); return true; }
static inline L_R15 new_L_R15(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R15)); *h = 0; return (L_R15){(R15 *)(h + 1), 0, cap}; }
static inline void push_L_R15(Ctx *c, L_R15 *l, R15 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R15 m = new_L_R15(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R15) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R15)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_R15(In *in, L_R15 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_R15(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { R15 x; if (!dec_R15(in, &x)) return false; push_L_R15(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R16(In *in, R16 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "low", 3)) { if (!dec_Int(in, &v->f_low)) return bad(in, "`low`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 4: if (!memcmp(k.p, "rows", 4)) { if (!dec_L_R15(in, &v->f_rows)) return bad(in, "`rows`: a value of the type Row[] is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "worth", 5)) { if (!dec_Float(in, &v->f_worth)) return bad(in, "`worth`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`rows` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`low` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`worth` is missing"); return true; }
static bool dec_R5(In *in, R5 *v);
static bool dec_R2(In *in, R2 *v);
static bool dec_Json(In *in, Str *v);
static bool dec_Json(In *in, Str *v) { return get_skip(in, v); }
static bool dec_R1(In *in, R1 *v);
static bool dec_L_R1(In *in, L_R1 *v);
static bool dec_L_R1(In *in, L_R1 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_R1(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { R1 x; if (!dec_R1(in, &x)) return false; push_L_R1(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R1(In *in, R1 *v) { v->f_note.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "kids", 4)) { if (!dec_L_R1(in, &v->f_kids)) return bad(in, "`kids`: a value of the type Tree[] is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "note", 4)) { if (!dec_O_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`name` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`kids` is missing"); return true; }
static bool dec_L_L_Int(In *in, L_L_Int *v);
static bool dec_L_Int(In *in, L_Int *v);
static inline L_Int new_L_Int(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(int64_t)); *h = 0; return (L_Int){(int64_t *)(h + 1), 0, cap}; }
static inline void push_L_Int(Ctx *c, L_Int *l, int64_t v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Int m = new_L_Int(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(int64_t) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(int64_t)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_Int(In *in, L_Int *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Int(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { int64_t x; if (!dec_Int(in, &x)) return false; push_L_Int(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static inline L_L_Int new_L_L_Int(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(L_Int)); *h = 0; return (L_L_Int){(L_Int *)(h + 1), 0, cap}; }
static inline void push_L_L_Int(Ctx *c, L_L_Int *l, L_Int v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_L_Int m = new_L_L_Int(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(L_Int) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(L_Int)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_L_Int(In *in, L_L_Int *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_L_Int(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { L_Int x; if (!dec_L_Int(in, &x)) return false; push_L_L_Int(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_L_E0(In *in, L_E0 *v);
static bool dec_E0(In *in, E0 *v);
static bool dec_E0(In *in, E0 *v) { if (in->depth > 128) return bad(in, "this is nested too deep"); in->depth++; Str k; bool open = take(in, '{'); if (!get_str(in, &k)) return bad(in, "a variant is needed"); if (open && !take(in, ':')) return bad(in, "`:` is missing");
  if (!open && str_eq(k, S("Dot"))) { v->tag = 0; in->depth--; return true; }
  if (open && str_eq(k, S("Circle"))) { v->tag = 1; if (!dec_Float(in, &(*v).u.v1.a0)) return false; in->depth--; return take(in, '}') || bad(in, "one variant is needed"); }
  if (open && str_eq(k, S("Box"))) { v->tag = 2; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "w", 1)) { if (!dec_Float(in, &(*v).u.v2.a0)) return bad(in, "`w`: a value of the type Float is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "h", 1)) { if (!dec_Float(in, &(*v).u.v2.a1)) return bad(in, "`h`: a value of the type Float is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`w` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`h` is missing"); in->depth--; return take(in, '}') || bad(in, "one variant is needed"); }
  if (open && str_eq(k, S("Pair"))) { v->tag = 3; if (!take(in, '[')) return bad(in, "a list is needed"); if (!dec_Int(in, &(*v).u.v3.a0)) return bad(in, "a value is missing"); if (!take(in, ',') || !dec_Str(in, &(*v).u.v3.a1)) return bad(in, "a value is missing"); if (!take(in, ']')) return bad(in, "a list is too long"); in->depth--; return take(in, '}') || bad(in, "one variant is needed"); }
  return bad(in, "no such variant"); }
static inline L_E0 new_L_E0(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(E0)); *h = 0; return (L_E0){(E0 *)(h + 1), 0, cap}; }
static inline void push_L_E0(Ctx *c, L_E0 *l, E0 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_E0 m = new_L_E0(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(E0) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(E0)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_E0(In *in, L_E0 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_E0(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { E0 x; if (!dec_E0(in, &x)) return false; push_L_E0(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "raw", 3)) { if (!dec_Json(in, &v->f_raw)) return bad(in, "`raw`: a value of the type Json is needed"); seen |= 1ull << 2; continue; } break;
    case 4: if (!memcmp(k.p, "tree", 4)) { if (!dec_R1(in, &v->f_tree)) return bad(in, "`tree`: a value of the type Tree is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "grid", 4)) { if (!dec_L_L_Int(in, &v->f_grid)) return bad(in, "`grid`: a value of the type Int[][] is needed"); seen |= 1ull << 3; continue; } break;
    case 6: if (!memcmp(k.p, "shapes", 6)) { if (!dec_L_E0(in, &v->f_shapes)) return bad(in, "`shapes`: a value of the type Shape[] is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`tree` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`shapes` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`raw` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`grid` is missing"); return true; }
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "all", 3)) { if (!dec_R2(in, &v->f_all)) return bad(in, "`all`: a value of the type All is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`all` is missing"); return true; }
static void enc_R2(Buf *b, const R2 *v);
static void enc_R1(Buf *b, const R1 *v);
static void enc_L_R1(Buf *b, const L_R1 *v);
static void enc_L_R1(Buf *b, const L_R1 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R1(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R1(Buf *b, const R1 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"name\":"); enc_Str(b, &v->f_name); if (more) put_c(b, ','); more = true; put_lit(b, "\"kids\":"); enc_L_R1(b, &v->f_kids); if (v->f_note.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"note\":"); enc_Str(b, &v->f_note.v); } put_c(b, '}'); }
static void enc_L_E0(Buf *b, const L_E0 *v);
static void enc_E0(Buf *b, const E0 *v);
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_E0(Buf *b, const E0 *v) { switch (v->tag) {
  case 0: put_lit(b, "\"Dot\""); break;
  case 1: put_lit(b, "{\"Circle\":"); enc_Float(b, &(*v).u.v1.a0); put_c(b, '}'); break;
  case 2: put_lit(b, "{\"Box\":");  put_lit(b, "{\"w\":"); enc_Float(b, &(*v).u.v2.a0); put_lit(b, ",\"h\":"); enc_Float(b, &(*v).u.v2.a1); put_c(b, '}'); put_c(b, '}'); break;
  case 3: put_lit(b, "{\"Pair\":"); put_c(b, '['); enc_Int(b, &(*v).u.v3.a0); put_c(b, ','); enc_Str(b, &(*v).u.v3.a1); put_c(b, ']'); put_c(b, '}'); break;
  } }
static void enc_L_E0(Buf *b, const L_E0 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_E0(b, &v->p[i]); } put_c(b, ']'); }
static void enc_Json(Buf *b, const Str *v);
static void enc_Json(Buf *b, const Str *v) { put_raw(b, v->p, (size_t)v->n); }
static void enc_L_L_Int(Buf *b, const L_L_Int *v);
static void enc_L_Int(Buf *b, const L_Int *v);
static void enc_L_Int(Buf *b, const L_Int *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Int(b, &v->p[i]); } put_c(b, ']'); }
static void enc_L_L_Int(Buf *b, const L_L_Int *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_L_Int(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"tree\":"); enc_R1(b, &v->f_tree); put_lit(b, ",\"shapes\":"); enc_L_E0(b, &v->f_shapes); put_lit(b, ",\"raw\":"); enc_Json(b, &v->f_raw); put_lit(b, ",\"grid\":"); enc_L_L_Int(b, &v->f_grid); put_c(b, '}'); }
static bool dec_R8(In *in, R8 *v);
static bool dec_R8(In *in, R8 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "all", 3)) { if (!dec_R2(in, &v->f_all)) return bad(in, "`all`: a value of the type All is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`all` is missing"); return true; }
static void enc_R6(Buf *b, const R6 *v);
static void enc_R6(Buf *b, const R6 *v) {  put_lit(b, "{\"nodes\":"); enc_Int(b, &v->f_nodes); put_lit(b, ",\"area\":"); enc_Float(b, &v->f_area); put_lit(b, ",\"text\":"); enc_Str(b, &v->f_text); put_lit(b, ",\"grid\":"); enc_L_L_Int(b, &v->f_grid); put_lit(b, ",\"longest\":"); enc_Str(b, &v->f_longest); put_c(b, '}'); }
static bool dec_R9(In *in, R9 *v);
static bool dec_R9(In *in, R9 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "tree", 4)) { if (!dec_R1(in, &v->f_tree)) return bad(in, "`tree`: a value of the type Tree is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`tree` is missing"); return true; }
static bool dec_R10(In *in, R10 *v);
static bool dec_R10(In *in, R10 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`name` is missing"); return true; }
static void enc_O_R1(Buf *b, const O_R1 *v);
static void enc_O_R1(Buf *b, const O_R1 *v) { if (v->some) enc_R1(b, &v->v); else put_lit(b, "null"); }
static bool dec_R11(In *in, R11 *v);
static bool dec_R11(In *in, R11 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`name` is missing"); return true; }
static void enc_Bool(Buf *b, const bool *v);
static void enc_Bool(Buf *b, const bool *v) { if (*v) put_lit(b, "true"); else put_lit(b, "false"); }
static bool dec_R12(In *in, R12 *v);
static bool dec_R12(In *in, R12 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "a", 1)) { if (!dec_Int(in, &v->f_a)) return bad(in, "`a`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "b", 1)) { if (!dec_Int(in, &v->f_b)) return bad(in, "`b`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`a` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`b` is missing"); return true; }
static bool dec_R13(In *in, R13 *v);
static bool dec_R13(In *in, R13 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "i", 1)) { if (!dec_Int(in, &v->f_i)) return bad(in, "`i`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 2: if (!memcmp(k.p, "xs", 2)) { if (!dec_L_Int(in, &v->f_xs)) return bad(in, "`xs`: a value of the type Int[] is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`xs` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`i` is missing"); return true; }
static bool dec_R17(In *in, R17 *v);
static bool dec_L_L_Str(In *in, L_L_Str *v);
static bool dec_L_Str(In *in, L_Str *v);
static bool dec_L_Str(In *in, L_Str *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Str(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Str(in, &x)) return false; push_L_Str(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static inline L_L_Str new_L_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(L_Str)); *h = 0; return (L_L_Str){(L_Str *)(h + 1), 0, cap}; }
static inline void push_L_L_Str(Ctx *c, L_L_Str *l, L_Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_L_Str m = new_L_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(L_Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(L_Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_L_Str(In *in, L_L_Str *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_L_Str(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { L_Str x; if (!dec_L_Str(in, &x)) return false; push_L_L_Str(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R17(In *in, R17 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "groups", 6)) { if (!dec_L_L_Str(in, &v->f_groups)) return bad(in, "`groups`: a value of the type String[][] is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`groups` is missing"); return true; }
static Table table0; // Trees
static int64_t fn0(Ctx *c, const R1 *v0);
static double fn1(Ctx *c, const E0 *v0);
static R2 fn2(Ctx *c, const R2 *v0);
static R6 fn3(Ctx *c, const R2 *v0);
static Str fn4(Ctx *c, Str v0, Str v1);
static int64_t fn5(Ctx *c, const R1 *v0);
static O_R1 fn6(Ctx *c, Str v0);
static bool fn7(Ctx *c, Str v0);
static int64_t fn8(Ctx *c, int64_t v0, int64_t v1);
static int64_t fn9(Ctx *c, L_Int v0, int64_t v1);
static double fn10(Ctx *c, L_L_Str v0);
typedef struct { L_L_Str in; L_R16 out; } t49env;
static void t49f(Ctx *c, void *env_, int64_t i) { t49env *env = env_;  L_Str v1 = env->in.p[i]; (void)v1;
R14 t50 = {.f_skus = v1};
Pending t51; { size_t t52 = call_begin(c, S("dashboard::page"), &t51);
enc_R14(&tx, &t50);
call_end(t52); }
Reply t53 = call_wait(c, t51);
if (UNLIKELY(!t53.ok)) {
reply_fail(c, t53); }
R16 t54; { In in = {t53.value.p, t53.value.p + t53.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R16(&in, &t54))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
env->out.p[i] = t54; return;
}

// count
static int64_t fn0(Ctx *c, const R1 *v0) {
(void)v0;
int64_t t1 = 1LL;
for (int64_t t2 = 0; t2 < (*v0).f_kids.n; t2++) {
int64_t v1 = t1; (void)v1;
R1 v2 = (*v0).f_kids.p[t2]; (void)v2;
int64_t t3 = fn0(c, &v2);
t1 = i_add(c, v1, t3, 17); }
return t1;
NEVER(int64_t);
}
// area
static double fn1(Ctx *c, const E0 *v0) {
(void)v0;
double t4;
if ((*v0).tag == 0) { 
t4 = 0.0;
goto L5;
}
if ((*v0).tag == 1) { double v1 = (*v0).u.v1.a0; (void)v1; 
if ((v1 > 100.0)) {
t4 = -1.0;
goto L5;
}}
if ((*v0).tag == 1) { double v2 = (*v0).u.v1.a0; (void)v2; 
t4 = ((3.0 * v2) * v2);
goto L5;
}
if ((*v0).tag == 2) { double v3 = (*v0).u.v2.a0; (void)v3; double v4 = (*v0).u.v2.a1; (void)v4; 
t4 = (v3 * v4);
goto L5;
}
if ((*v0).tag == 3) { int64_t v5 = (*v0).u.v3.a0; (void)v5; 
t4 = ((double)v5);
goto L5;
}
__builtin_unreachable();
L5:;
return t4;
NEVER(double);
}
// echo
static R2 fn2(Ctx *c, const R2 *v0) {
(void)v0;
return (*v0);
NEVER(R2);
}
// work
static R6 fn3(Ctx *c, const R2 *v0) {
(void)v0;
L_L_Int t7 = (*v0).f_grid; { char *at = alloc(c, size_L_L_Int(&t7)); move_L_L_Int(&t7, &at); }
L_L_Int v1 = t7; (void)v1;
L_L_Int t8 = v1; { char *at = alloc(c, size_L_L_Int(&t8)); move_L_L_Int(&t8, &at); }
L_L_Int v2 = t8; (void)v2;
for (int64_t t10 = 0LL, t11 = v1.n; t10 < t11; t10++) { int64_t v3 = t10; (void)v3;

L_Int t12 = v1.p[idx(c, v3, v1.n, 42)];
for (int64_t t14 = 0LL, t15 = t12.n; t14 < t15; t14++) { int64_t v4 = t14; (void)v4;

L_Int t16 = v1.p[idx(c, v3, v1.n, 42)];
L_Int t17 = v2.p[idx(c, v3, v2.n, 42)];
v1.p[idx(c, v3, v1.n, 42)].p[idx(c, v4, v1.p[idx(c, v3, v1.n, 42)].n, 42)] = i_add(c, i_mul(c, t16.p[idx(c, v4, t16.n, 42)], 2LL, 42), t17.p[idx(c, v4, t17.n, 42)], 42);
}
}
L_Str t18 = new_L_Str(c, 1);
t18.n = TAKEN(t18) = 0;
L_Str v5 = t18; (void)v5;
for (int64_t t19 = 0; t19 < (*v0).f_tree.f_kids.n; t19++) { R1 v6 = (*v0).f_tree.f_kids.p[t19]; (void)v6;

Str t20 = S("skip");
if (str_has(v6.f_name, t20)) {
continue;
}
Str t23 = str_trim(v6.f_name);
Str t25 = str_upper(c, t23);
push_L_Str(c, &v5, t25);
if ((v5.n == 3LL)) {
break;
}
}
Str t27;
if (1) { L_Str v7 = v5; (void)v7; 
Str t29 = S("");
for (int64_t t30 = 0; t30 < v7.n; t30++) {
Str v8 = t29; (void)v8;
Str v9 = v7.p[t30]; (void)v9;
Str t31 = fn4(c, v8, v9);
t29 = t31; }
t27 = t29;
goto L28;
}
__builtin_unreachable();
L28:;
Str v10 = t27; (void)v10;
int64_t t32 = fn0(c, &(*v0).f_tree);
L_Float t33 = new_L_Float(c, (*v0).f_shapes.n + 1);
for (int64_t t34 = 0; t34 < (*v0).f_shapes.n; t34++) {
E0 v11 = (*v0).f_shapes.p[t34]; (void)v11;
double t35 = fn1(c, &v11);
t33.p[t33.n] = t35; t33.n++; } TAKEN(t33) = t33.n;
double t36 = 0.0;
for (int64_t t37 = 0; t37 < t33.n; t37++) {
double v12 = t36; (void)v12;
double v13 = t33.p[t37]; (void)v13;
t36 = (v12 + v13); }
Str t38 = S("+");
scratch.n = 0; for (int64_t i = 0; i < v5.n; i++) { if (i) put_raw(&scratch, t38.p, (size_t)t38.n); put_raw(&scratch, v5.p[i].p, (size_t)v5.p[i].n); } Str t39 = str_of_buf(c, scratch.p, scratch.n);
R6 t40 = {.f_nodes = t32, .f_area = t36, .f_text = t39, .f_grid = v1, .f_longest = v10};
return t40;
NEVER(R6);
}
// if_longer
static Str fn4(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
if ((v1.n > v0.n)) {
return v1;
}
return v0;
NEVER(Str);
}
// keep
static int64_t fn5(Ctx *c, const R1 *v0) {
(void)v0;
Mark t43 = *c->rg;
{ R1 v = (*v0); R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), (*v0).f_name, at); }
region_reset(c->rg, &t43);
int64_t t45n; Entry **t45e = table_all(c, (&table0), &t45n); L_R1 t45 = new_L_R1(c, t45n + 1); for (int64_t i = 0; i < t45n; i++) t45.p[i] = *(R1 *)t45e[i]->value; t45.n = TAKEN(t45) = t45n;
return t45.n;
NEVER(int64_t);
}
// kept
static O_R1 fn6(Ctx *c, Str v0) {
(void)v0;
O_R1 t47; { R1 *at = table_get((&table0), v0); t47.some = at != NULL; if (at) t47.v = *at; }
return t47;
NEVER(O_R1);
}
// drop
static bool fn7(Ctx *c, Str v0) {
(void)v0;
bool t48 = table_delete((&table0), v0);
return t48;
NEVER(bool);
}
// overflow
static int64_t fn8(Ctx *c, int64_t v0, int64_t v1) {
(void)v0;
(void)v1;
return i_mul(c, v0, v1, 88);
NEVER(int64_t);
}
// at
static int64_t fn9(Ctx *c, L_Int v0, int64_t v1) {
(void)v0;
(void)v1;
return v0.p[idx(c, v1, v0.n, 94)];
NEVER(int64_t);
}
// pages
static double fn10(Ctx *c, L_L_Str v0) {
(void)v0;
t49env t49e = {.in = v0, .out = new_L_R16(c, v0.n + 1)}; t49e.out.n = TAKEN(t49e.out) = v0.n; each(c, v0.n, 256, t49f, &t49e); if (UNLIKELY(c->err)) { double x_ = {0}; return x_; }
L_R16 v2 = t49e.out; (void)v2;
double t55 = 0.0;
for (int64_t t56 = 0; t56 < v2.n; t56++) {
double v3 = t55; (void)v3;
R16 v4 = v2.p[t56]; (void)v4;
t55 = (v3 + v4.f_worth); }
return t55;
NEVER(double);
}

static void run2(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R2 r = fn2(c, &a.f_all); if (LIKELY(!c->err)) { out->n = 0; enc_R2(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R8 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R8(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R6 r = fn3(c, &a.f_all); if (LIKELY(!c->err)) { out->n = 0; enc_R6(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R9 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R9(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn5(c, &a.f_tree); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  R10 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R10(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  O_R1 r = fn6(c, a.f_name); if (LIKELY(!c->err)) { out->n = 0; enc_O_R1(out, &r); }
}
static void run7(Ctx *c, Str data, Buf *out) {
  R11 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  bool r = fn7(c, a.f_name); if (LIKELY(!c->err)) { out->n = 0; enc_Bool(out, &r); }
}
static void run8(Ctx *c, Str data, Buf *out) {
  R12 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R12(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn8(c, a.f_a, a.f_b); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run9(Ctx *c, Str data, Buf *out) {
  R13 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R13(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn9(c, a.f_xs, a.f_i); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run10(Ctx *c, Str data, Buf *out) {
  R17 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R17(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  double r = fn10(c, a.f_groups); if (LIKELY(!c->err)) { out->n = 0; enc_Float(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"kinds::echo", "{\"type\":\"registerfunction\",\"id\":\"kinds::echo\",\"description\":\"Gives back what it gets\",\"request_format\":{\"type\":\"object\",\"properties\":{\"all\":{\"type\":\"object\",\"properties\":{\"tree\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Tree\",\"type\":\"object\"}},\"note\":{\"type\":\"string\"}},\"required\":[\"name\",\"kids\"],\"title\":\"Tree\"},\"shapes\":{\"type\":\"array\",\"items\":{\"title\":\"Shape\",\"oneOf\":[{\"const\":\"Dot\"},{\"type\":\"object\",\"properties\":{\"Circle\":{\"type\":\"number\"}},\"required\":[\"Circle\"]},{\"type\":\"object\",\"properties\":{\"Box\":{\"type\":\"object\",\"properties\":{\"w\":{\"type\":\"number\"},\"h\":{\"type\":\"number\"}},\"required\":[\"w\",\"h\"]}},\"required\":[\"Box\"]},{\"type\":\"object\",\"properties\":{\"Pair\":{\"type\":\"array\",\"items\":[{\"type\":\"integer\"},{\"type\":\"string\"}]}},\"required\":[\"Pair\"]}]}},\"raw\":{},\"grid\":{\"type\":\"array\",\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}}}},\"required\":[\"tree\",\"shapes\",\"raw\",\"grid\"],\"title\":\"All\"}},\"required\":[\"all\"],\"title\":\"echo input\",\"x-iii-args\":[\"all\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"tree\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Tree\",\"type\":\"object\"}},\"note\":{\"type\":\"string\"}},\"required\":[\"name\",\"kids\"],\"title\":\"Tree\"},\"shapes\":{\"type\":\"array\",\"items\":{\"title\":\"Shape\",\"oneOf\":[{\"const\":\"Dot\"},{\"type\":\"object\",\"properties\":{\"Circle\":{\"type\":\"number\"}},\"required\":[\"Circle\"]},{\"type\":\"object\",\"properties\":{\"Box\":{\"type\":\"object\",\"properties\":{\"w\":{\"type\":\"number\"},\"h\":{\"type\":\"number\"}},\"required\":[\"w\",\"h\"]}},\"required\":[\"Box\"]},{\"type\":\"object\",\"properties\":{\"Pair\":{\"type\":\"array\",\"items\":[{\"type\":\"integer\"},{\"type\":\"string\"}]}},\"required\":[\"Pair\"]}]}},\"raw\":{},\"grid\":{\"type\":\"array\",\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}}}},\"required\":[\"tree\",\"shapes\",\"raw\",\"grid\"],\"title\":\"All\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, false, false, true, NULL},
  {"kinds::work", "{\"type\":\"registerfunction\",\"id\":\"kinds::work\",\"description\":\"Uses most of the language\",\"request_format\":{\"type\":\"object\",\"properties\":{\"all\":{\"type\":\"object\",\"properties\":{\"tree\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Tree\",\"type\":\"object\"}},\"note\":{\"type\":\"string\"}},\"required\":[\"name\",\"kids\"],\"title\":\"Tree\"},\"shapes\":{\"type\":\"array\",\"items\":{\"title\":\"Shape\",\"oneOf\":[{\"const\":\"Dot\"},{\"type\":\"object\",\"properties\":{\"Circle\":{\"type\":\"number\"}},\"required\":[\"Circle\"]},{\"type\":\"object\",\"properties\":{\"Box\":{\"type\":\"object\",\"properties\":{\"w\":{\"type\":\"number\"},\"h\":{\"type\":\"number\"}},\"required\":[\"w\",\"h\"]}},\"required\":[\"Box\"]},{\"type\":\"object\",\"properties\":{\"Pair\":{\"type\":\"array\",\"items\":[{\"type\":\"integer\"},{\"type\":\"string\"}]}},\"required\":[\"Pair\"]}]}},\"raw\":{},\"grid\":{\"type\":\"array\",\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}}}},\"required\":[\"tree\",\"shapes\",\"raw\",\"grid\"],\"title\":\"All\"}},\"required\":[\"all\"],\"title\":\"work input\",\"x-iii-args\":[\"all\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"nodes\":{\"type\":\"integer\"},\"area\":{\"type\":\"number\"},\"text\":{\"type\":\"string\"},\"grid\":{\"type\":\"array\",\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}}},\"longest\":{\"type\":\"string\"}},\"required\":[\"nodes\",\"area\",\"text\",\"grid\",\"longest\"]},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, false, false, true, NULL},
  {"kinds::keep", "{\"type\":\"registerfunction\",\"id\":\"kinds::keep\",\"description\":\"Keeps a tree and gives how many there are\",\"request_format\":{\"type\":\"object\",\"properties\":{\"tree\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Tree\",\"type\":\"object\"}},\"note\":{\"type\":\"string\"}},\"required\":[\"name\",\"kids\"],\"title\":\"Tree\"}},\"required\":[\"tree\"],\"title\":\"keep input\",\"x-iii-args\":[\"tree\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"kinds:Trees\",\"place\":{\"memory\":\"Trees\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"kinds:Trees\",\"place\":{\"memory\":\"Trees\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run5, false, false, false, NULL},
  {"kinds::kept", "{\"type\":\"registerfunction\",\"id\":\"kinds::kept\",\"description\":\"A tree that was kept\",\"request_format\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"}},\"required\":[\"name\"],\"title\":\"kept input\",\"x-iii-args\":[\"name\"]},\"response_format\":{\"type\":[\"object\",\"null\"],\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Tree\",\"type\":\"object\"}},\"note\":{\"type\":\"string\"}},\"required\":[\"name\",\"kids\"],\"title\":\"Tree\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"kinds:Trees\",\"place\":{\"memory\":\"Trees\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, false, false, false, NULL},
  {"kinds::drop", "{\"type\":\"registerfunction\",\"id\":\"kinds::drop\",\"description\":\"Forgets a tree\",\"request_format\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"}},\"required\":[\"name\"],\"title\":\"drop input\",\"x-iii-args\":[\"name\"]},\"response_format\":{\"type\":\"boolean\"},\"effects\":{\"list\":[{\"kind\":\"delete\",\"name\":\"kinds:Trees\",\"place\":{\"memory\":\"Trees\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run7, false, false, false, NULL},
  {"kinds::overflow", "{\"type\":\"registerfunction\",\"id\":\"kinds::overflow\",\"description\":\"Multiplies\",\"request_format\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"integer\"},\"b\":{\"type\":\"integer\"}},\"required\":[\"a\",\"b\"],\"title\":\"overflow input\",\"x-iii-args\":[\"a\",\"b\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run8, false, false, true, NULL},
  {"kinds::at", "{\"type\":\"registerfunction\",\"id\":\"kinds::at\",\"description\":\"One element\",\"request_format\":{\"type\":\"object\",\"properties\":{\"xs\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}},\"i\":{\"type\":\"integer\"}},\"required\":[\"xs\",\"i\"],\"title\":\"at input\",\"x-iii-args\":[\"xs\",\"i\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run9, false, false, true, NULL},
  {"kinds::pages", "{\"type\":\"registerfunction\",\"id\":\"kinds::pages\",\"description\":\"Calls in calls, many at once\",\"request_format\":{\"type\":\"object\",\"properties\":{\"groups\":{\"type\":\"array\",\"items\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}},\"required\":[\"groups\"],\"title\":\"pages input\",\"x-iii-args\":[\"groups\"]},\"response_format\":{\"type\":\"number\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"dashboard::page\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"stock::get\",\"from\":{\"function\":\"dashboard::page\",\"grade\":\"confirmed\"}},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"dashboard::page\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run10, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_kinds = {"kinds", functions, 8, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_kinds};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
