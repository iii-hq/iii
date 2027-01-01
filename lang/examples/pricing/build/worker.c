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
typedef struct R1 R1;
struct R1 { Str f_sku; double f_price; int64_t f_qty; };
typedef struct R2 R2;
struct R2 { double f_total; double f_discount; int64_t f_lines; };
typedef struct { bool some; Str v; } O_Str;
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { Str a0; int64_t a1; } v1; } u; };
typedef struct R4 R4;
struct R4 { L_R1 f_lines; O_Str f_coupon; };
static bool dec_R4(In *in, R4 *v);
static bool dec_L_R1(In *in, L_R1 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_Int(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Int is needed"); seen |= 1ull << 2; continue; } break;
    case 5: if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`price` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`qty` is missing"); return true; }
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_R1(In *in, L_R1 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_R1(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { R1 x; if (!dec_R1(in, &x)) return false; push_L_R1(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R4(In *in, R4 *v) { v->f_coupon.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "lines", 5)) { if (!dec_L_R1(in, &v->f_lines)) return bad(in, "`lines`: a value of the type Line[] is needed"); seen |= 1ull << 0; continue; } break;
    case 6: if (!memcmp(k.p, "coupon", 6)) { if (!dec_O_Str(in, &v->f_coupon)) return bad(in, "`coupon`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`lines` is missing"); return true; }
static void enc_R2(Buf *b, const R2 *v);
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"total\":"); enc_Float(b, &v->f_total); put_lit(b, ",\"discount\":"); enc_Float(b, &v->f_discount); put_lit(b, ",\"lines\":"); enc_Int(b, &v->f_lines); put_c(b, '}'); }
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static double fn0(Ctx *c, L_R1 v0);
static R2 fn1(Ctx *c, L_R1 v0, O_Str v1);

// subtotal
static double fn0(Ctx *c, L_R1 v0) {
(void)v0;
double t1 = 0.0;
for (int64_t t2 = 0; t2 < v0.n; t2++) {
double v1 = t1; (void)v1;
R1 v2 = v0.p[t2]; (void)v2;
t1 = (v1 + (v2.f_price * ((double)v2.f_qty))); }
return t1;
NEVER(double);
}
// quote
static R2 fn1(Ctx *c, L_R1 v0, O_Str v1) {
(void)v0;
(void)v1;
if ((v0.n == 0LL)) {
E0 t5; t5.tag = 0;
E0 *t5e = alloc(c, sizeof *t5e); *t5e = t5; c->err = 1; c->errv = t5e; { R2 x_ = {0}; return x_; }
}
for (int64_t t6 = 0; t6 < v0.n; t6++) { R1 v2 = v0.p[t6]; (void)v2;

if ((v2.f_qty <= 0LL)) {
E0 t7; t7.tag = 1; t7.u.v1.a0 = v2.f_sku; t7.u.v1.a1 = v2.f_qty;
E0 *t7e = alloc(c, sizeof *t7e); *t7e = t7; c->err = 1; c->errv = t7e; { R2 x_ = {0}; return x_; }
}
}
Mark t8 = *c->rg;
double t9 = fn0(c, v0);
double v3 = t9; (void)v3;
region_reset(c->rg, &t8);
double t10;
if (v1.some && str_eq(v1.v, S("TEN"))) { 
t10 = 0.1;
goto L11;
}
if (v1.some) { Str v4 = v1.v; (void)v4; 
Str t12 = S("VIP");
if (str_starts(v4, t12)) {
t10 = 0.25;
goto L11;
}}
if (1) { 
t10 = 0.0;
goto L11;
}
__builtin_unreachable();
L11:;
double v5 = t10; (void)v5;
double t14 = (v3 * (1.0 - v5));
double t15 = (v3 * v5);
R2 t17 = {.f_total = t14, .f_discount = t15, .f_lines = v0.n};
return t17;
NEVER(R2);
}

static void run1(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R2 r = fn1(c, a.f_lines, a.f_coupon); if (LIKELY(!c->err)) { out->n = 0; enc_R2(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"empty_basket\",\"message\":\"EmptyBasket\"");  put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"bad_quantity\",\"message\":\"BadQuantity\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v1.a0); put_lit(b, ",\"qty\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"pricing::quote", "{\"type\":\"registerfunction\",\"id\":\"pricing::quote\",\"description\":\"The price of a basket\",\"request_format\":{\"type\":\"object\",\"properties\":{\"lines\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\",\"description\":\"What is bought.\"},\"price\":{\"type\":\"number\"},\"qty\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"price\",\"qty\"],\"title\":\"Line\"}},\"coupon\":{\"type\":\"string\"}},\"required\":[\"lines\"],\"title\":\"quote input\",\"x-iii-args\":[\"lines\",\"coupon\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"total\":{\"type\":\"number\"},\"discount\":{\"type\":\"number\"},\"lines\":{\"type\":\"integer\"}},\"required\":[\"total\",\"discount\",\"lines\"],\"title\":\"Quote\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"empty_basket\",\"payload\":{\"type\":\"object\",\"properties\":{},\"required\":[]}},{\"code\":\"bad_quantity\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"qty\"]}}]}}", run1, false, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_pricing = {"pricing", functions, 1, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_pricing};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
