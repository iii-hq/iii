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
typedef struct R3 R3;
struct R3 { double f_x; double f_y; };
typedef struct R1 R1;
struct R1 { Str f_id; Str f_name; };
typedef struct R2 R2;
struct R2 { Str f_id; Str f_name; int64_t f_level; };
typedef struct { int64_t *p; int64_t n, cap; } L_Int;
typedef struct R13 R13;
struct R13 { Str f_order; int64_t f_qty; double f_each; double f_off; };
typedef struct R14 R14;
struct R14 { R1 f_user; int64_t f_level; };
typedef struct R15 R15;
struct R15 { L_Int f_qty; };
static bool dec_R13(In *in, R13 *v);
static bool dec_N2(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool fn1(Ctx *c, int64_t v0);
static bool dec_N2(In *in, int64_t *v) { if (!dec_Int(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn1(&c, *v)) || bad(in, "this is no Quantity: `it > 0 && it <= 1000` is not true"); }
static bool dec_N5(In *in, double *v);
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool fn3(Ctx *c, double v0);
static bool dec_N5(In *in, double *v) { if (!dec_Float(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn3(&c, *v)) || bad(in, "this is no Rate: `it >= 0.0 && it < 1.0` is not true"); }
static bool dec_N4(In *in, double *v);
static bool dec_N4(In *in, double *v) { return dec_Float(in, v); }
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_R13(In *in, R13 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "qty", 3)) { if (!dec_N2(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Quantity is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "off", 3)) { if (!dec_N5(in, &v->f_off)) return bad(in, "`off`: a value of the type Rate is needed"); seen |= 1ull << 3; continue; } break;
    case 4: if (!memcmp(k.p, "each", 4)) { if (!dec_N4(in, &v->f_each)) return bad(in, "`each`: a value of the type Usd is needed"); seen |= 1ull << 2; continue; } break;
    case 5: if (!memcmp(k.p, "order", 5)) { if (!dec_N0(in, &v->f_order)) return bad(in, "`order`: a value of the type OrderId is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`order` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`qty` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`each` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`off` is missing"); return true; }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static bool dec_R14(In *in, R14 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_N1(In *in, Str *v);
static bool fn0(Ctx *c, Str v0);
static bool dec_N1(In *in, Str *v) { if (!dec_Str(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn0(&c, *v)) || bad(in, "this is no CustomerId: `it.starts_with(\"cus_\")` is not true"); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_N1(in, &v->f_id)) return bad(in, "`id`: a value of the type CustomerId is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`name` is missing"); return true; }
static bool dec_R14(In *in, R14 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "user", 4)) { if (!dec_R1(in, &v->f_user)) return bad(in, "`user`: a value of the type User is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "level", 5)) { if (!dec_Int(in, &v->f_level)) return bad(in, "`level`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`user` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`level` is missing"); return true; }
static void enc_R2(Buf *b, const R2 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_lit(b, ",\"name\":"); enc_Str(b, &v->f_name); put_lit(b, ",\"level\":"); enc_Int(b, &v->f_level); put_c(b, '}'); }
static bool dec_R15(In *in, R15 *v);
static bool dec_L_N3(In *in, L_Int *v);
static bool dec_N3(In *in, int64_t *v);
static bool fn2(Ctx *c, int64_t v0);
static bool dec_N3(In *in, int64_t *v) { if (!dec_Int(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn2(&c, *v)) || bad(in, "this is no Even: `it > 0 && it <= 1000 && (it % 2) == 0` is not true"); }
static inline L_Int new_L_Int(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(int64_t)); *h = 0; return (L_Int){(int64_t *)(h + 1), 0, cap}; }
static inline void push_L_Int(Ctx *c, L_Int *l, int64_t v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Int m = new_L_Int(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(int64_t) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(int64_t)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_N3(In *in, L_Int *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Int(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { int64_t x; if (!dec_N3(in, &x)) return false; push_L_Int(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R15(In *in, R15 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "qty", 3)) { if (!dec_L_N3(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Even[] is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`qty` is missing"); return true; }
static bool fn0(Ctx *c, Str v0);
static bool fn1(Ctx *c, int64_t v0);
static bool fn2(Ctx *c, int64_t v0);
static bool fn3(Ctx *c, double v0);
static R3 fn4(Ctx *c, R3 v0, R3 v1);
static R3 fn5(Ctx *c, R3 v0, double v1);
static R3 fn6(Ctx *c, R3 v0);
static bool fn7(Ctx *c, R3 v0, R3 v1);
static Str fn8(Ctx *c, const R1 *v0);
static double fn9(Ctx *c, Str v0, int64_t v1, double v2, double v3);
static R2 fn10(Ctx *c, const R1 *v0, int64_t v1);
static int64_t fn11(Ctx *c, L_Int v0);

// (rule CustomerId)
static bool fn0(Ctx *c, Str v0) {
(void)v0;
Str t1 = S("cus_");
return str_starts(v0, t1);
NEVER(bool);
}
// (rule Quantity)
static bool fn1(Ctx *c, int64_t v0) {
(void)v0;
return ((v0 > 0LL) && (v0 <= 1000LL));
NEVER(bool);
}
// (rule Even)
static bool fn2(Ctx *c, int64_t v0) {
(void)v0;
return (((v0 > 0LL) && (v0 <= 1000LL)) && (i_rem(c, v0, 2LL, 4) == 0LL));
NEVER(bool);
}
// (rule Rate)
static bool fn3(Ctx *c, double v0) {
(void)v0;
return ((v0 >= 0.0) && (v0 < 1.0));
NEVER(bool);
}
// (+ Vec2 Vec2)
static R3 fn4(Ctx *c, R3 v0, R3 v1) {
(void)v0;
(void)v1;
double t3 = (v0.f_x + v1.f_x);
double t4 = (v0.f_y + v1.f_y);
R3 t5 = {.f_x = t3, .f_y = t4};
return t5;
NEVER(R3);
}
// (* Vec2 Float)
static R3 fn5(Ctx *c, R3 v0, double v1) {
(void)v0;
(void)v1;
double t6 = (v0.f_x * v1);
double t7 = (v0.f_y * v1);
R3 t8 = {.f_x = t6, .f_y = t7};
return t8;
NEVER(R3);
}
// (- Vec2)
static R3 fn6(Ctx *c, R3 v0) {
(void)v0;
double t9 = (-(v0.f_x));
double t10 = (-(v0.f_y));
R3 t11 = {.f_x = t9, .f_y = t10};
return t11;
NEVER(R3);
}
// (< Vec2 Vec2)
static bool fn7(Ctx *c, R3 v0, R3 v1) {
(void)v0;
(void)v1;
return (((v0.f_x * v0.f_x) + (v0.f_y * v0.f_y)) < ((v1.f_x * v1.f_x) + (v1.f_y * v1.f_y)));
NEVER(bool);
}
// greet
static Str fn8(Ctx *c, const R1 *v0) {
(void)v0;
scratch.n = 0;
put_lit(&scratch, "hello ");
put_raw(&scratch, (*v0).f_name.p, (size_t)(*v0).f_name.n);
put_lit(&scratch, " (");
put_raw(&scratch, (*v0).f_id.p, (size_t)(*v0).f_id.n);
put_lit(&scratch, ")");
Str t12 = str_of_buf(c, scratch.p, scratch.n);
return t12;
NEVER(Str);
}
// price
static double fn9(Ctx *c, Str v0, int64_t v1, double v2, double v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
return ((v2 * ((double)v1)) * (1.0 - v3));
NEVER(double);
}
// promote
static R2 fn10(Ctx *c, const R1 *v0, int64_t v1) {
(void)v0;
(void)v1;
R2 t14 = {.f_level = v1, .f_id = (*v0).f_id, .f_name = (*v0).f_name};
return t14;
NEVER(R2);
}
// pairs
static int64_t fn11(Ctx *c, L_Int v0) {
(void)v0;
int64_t t15 = 0LL;
for (int64_t t16 = 0; t16 < v0.n; t16++) {
int64_t v1 = t15; (void)v1;
int64_t v2 = v0.p[t16]; (void)v2;
t15 = i_add(c, v1, i_div(c, v2, 2LL, 30), 30); }
return t15;
NEVER(int64_t);
}

static void run9(Ctx *c, Str data, Buf *out) {
  R13 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R13(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  double r = fn9(c, a.f_order, a.f_qty, a.f_each, a.f_off); if (LIKELY(!c->err)) { out->n = 0; enc_Float(out, &r); }
}
static void run10(Ctx *c, Str data, Buf *out) {
  R14 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R14(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R2 r = fn10(c, &a.f_user, a.f_level); if (LIKELY(!c->err)) { out->n = 0; enc_R2(out, &r); }
}
static void run11(Ctx *c, Str data, Buf *out) {
  R15 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R15(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn11(c, a.f_qty); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"types::price", "{\"type\":\"registerfunction\",\"id\":\"types::price\",\"description\":\"What an order costs.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"order\":{\"type\":\"string\",\"title\":\"OrderId\"},\"qty\":{\"type\":\"integer\",\"title\":\"Quantity\",\"minimum\":1,\"maximum\":1000,\"x-iii-rule\":\"it > 0 && it <= 1000\"},\"each\":{\"type\":\"number\",\"title\":\"Usd\"},\"off\":{\"type\":\"number\",\"title\":\"Rate\",\"minimum\":0.0,\"exclusiveMaximum\":1.0,\"x-iii-rule\":\"it >= 0.0 && it < 1.0\"}},\"required\":[\"order\",\"qty\",\"each\",\"off\"],\"title\":\"price input\",\"x-iii-args\":[\"order\",\"qty\",\"each\",\"off\"]},\"response_format\":{\"type\":\"number\",\"title\":\"Usd\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run9, false, false, true, NULL},
  {"types::promote", "{\"type\":\"registerfunction\",\"id\":\"types::promote\",\"description\":\"Makes somebody an admin.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"user\":{\"type\":\"object\",\"properties\":{\"id\":{\"type\":\"string\",\"title\":\"CustomerId\",\"pattern\":\"^cus_\",\"x-iii-rule\":\"it.starts_with(\\\"cus_\\\")\"},\"name\":{\"type\":\"string\"}},\"required\":[\"id\",\"name\"],\"title\":\"User\"},\"level\":{\"type\":\"integer\"}},\"required\":[\"user\",\"level\"],\"title\":\"promote input\",\"x-iii-args\":[\"user\",\"level\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"id\":{\"type\":\"string\",\"title\":\"CustomerId\",\"pattern\":\"^cus_\",\"x-iii-rule\":\"it.starts_with(\\\"cus_\\\")\"},\"name\":{\"type\":\"string\"},\"level\":{\"type\":\"integer\"}},\"required\":[\"id\",\"name\",\"level\"],\"title\":\"Admin\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run10, false, false, true, NULL},
  {"types::pairs", "{\"type\":\"registerfunction\",\"id\":\"types::pairs\",\"description\":\"Every second one.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"qty\":{\"type\":\"array\",\"items\":{\"type\":\"integer\",\"title\":\"Even\",\"minimum\":1,\"maximum\":1000,\"x-iii-rule\":\"it > 0 && it <= 1000 && (it % 2) == 0\"}}},\"required\":[\"qty\"],\"title\":\"pairs input\",\"x-iii-args\":[\"qty\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run11, false, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_types = {"types", functions, 3, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_types};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
