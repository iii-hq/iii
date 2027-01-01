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
struct R1 { Str f_sku; int64_t f_left; };
typedef struct R2 R2;
struct R2 { L_R1 f_rows; int64_t f_low; double f_worth; };
typedef struct { Str *p; int64_t n, cap; } L_Str;
typedef struct R4 R4;
typedef struct { R4 *p; int64_t n, cap; } L_R4;
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_count; double f_price; };
typedef struct R3 R3;
struct R3 { Str f_sku; };
typedef struct { bool some; R4 v; } O_R4;
typedef struct { O_R4 *p; int64_t n, cap; } L_O_R4;
typedef struct R5 R5;
struct R5 { L_Str f_skus; };
typedef struct R6 R6;
struct R6 { Str f_a; Str f_b; Str f_c; };
static inline L_R4 new_L_R4(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R4)); *h = 0; return (L_R4){(R4 *)(h + 1), 0, cap}; }
static inline void push_L_R4(Ctx *c, L_R4 *l, R4 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R4 m = new_L_R4(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R4) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R4)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R3(Buf *b, const R3 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R3(Buf *b, const R3 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_c(b, '}'); }
static bool dec_O_R4(In *in, O_R4 *v);
static bool dec_R4(In *in, R4 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static bool dec_O_R4(In *in, O_R4 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R4(in, &v->v); }
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static inline L_O_R4 new_L_O_R4(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(O_R4)); *h = 0; return (L_O_R4){(O_R4 *)(h + 1), 0, cap}; }
static inline void push_L_O_R4(Ctx *c, L_O_R4 *l, O_R4 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_O_R4 m = new_L_O_R4(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(O_R4) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(O_R4)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_R5(In *in, R5 *v);
static bool dec_L_Str(In *in, L_Str *v);
static inline L_Str new_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Str){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Str(Ctx *c, L_Str *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Str m = new_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_Str(In *in, L_Str *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Str(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Str(in, &x)) return false; push_L_Str(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "skus", 4)) { if (!dec_L_Str(in, &v->f_skus)) return bad(in, "`skus`: a value of the type String[] is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`skus` is missing"); return true; }
static void enc_R2(Buf *b, const R2 *v);
static void enc_L_R1(Buf *b, const L_R1 *v);
static void enc_R1(Buf *b, const R1 *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"left\":"); enc_Int(b, &v->f_left); put_c(b, '}'); }
static void enc_L_R1(Buf *b, const L_R1 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R1(b, &v->p[i]); } put_c(b, ']'); }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"rows\":"); enc_L_R1(b, &v->f_rows); put_lit(b, ",\"low\":"); enc_Int(b, &v->f_low); put_lit(b, ",\"worth\":"); enc_Float(b, &v->f_worth); put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "a", 1)) { if (!dec_Str(in, &v->f_a)) return bad(in, "`a`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "b", 1)) { if (!dec_Str(in, &v->f_b)) return bad(in, "`b`: a value of the type String is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "c", 1)) { if (!dec_Str(in, &v->f_c)) return bad(in, "`c`: a value of the type String is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`a` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`b` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`c` is missing"); return true; }
static R2 fn0(Ctx *c, L_Str v0);
static int64_t fn1(Ctx *c, Str v0, Str v1, Str v2);
typedef struct { L_Str in; L_R4 out; } t1env;
static void t1f(Ctx *c, void *env_, int64_t i) { t1env *env = env_;  Str v1 = env->in.p[i]; (void)v1;
R3 t2 = {.f_sku = v1};
Pending t3; { size_t t4 = call_begin(c, S("stock::get"), &t3);
enc_R3(&tx, &t2);
call_end(t4); }
Reply t5 = call_wait(c, t3);
if (UNLIKELY(!t5.ok)) {
reply_fail(c, t5); }
O_R4 t6; { In in = {t5.value.p, t5.value.p + t5.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R4(&in, &t6))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R4 t7 = {.f_sku = v1, .f_count = 0LL, .f_price = 0.0};
env->out.p[i] = (t6.some ? t6.v : t7); return;
}

// page
static R2 fn0(Ctx *c, L_Str v0) {
(void)v0;
t1env t1e = {.in = v0, .out = new_L_R4(c, v0.n + 1)}; t1e.out.n = TAKEN(t1e.out) = v0.n; each(c, v0.n, 256, t1f, &t1e); if (UNLIKELY(c->err)) { R2 x_ = {0}; return x_; }
L_R4 v2 = t1e.out; (void)v2;
L_R1 t9 = new_L_R1(c, v2.n + 1);
for (int64_t t10 = 0; t10 < v2.n; t10++) {
R4 v3 = v2.p[t10]; (void)v3;
R1 t11 = {.f_sku = v3.f_sku, .f_left = v3.f_count};
t9.p[t9.n] = t11; t9.n++; } TAKEN(t9) = t9.n;
L_R4 t12 = new_L_R4(c, v2.n + 1);
for (int64_t t13 = 0; t13 < v2.n; t13++) {
R4 v4 = v2.p[t13]; (void)v4;
if ((v4.f_count < 5LL)) { t12.p[t12.n] = v2.p[t13]; t12.n++; } } TAKEN(t12) = t12.n;
double t15 = 0.0;
for (int64_t t16 = 0; t16 < v2.n; t16++) {
double v5 = t15; (void)v5;
R4 v6 = v2.p[t16]; (void)v6;
t15 = (v5 + (v6.f_price * ((double)v6.f_count))); }
R2 t18 = {.f_rows = t9, .f_low = t12.n, .f_worth = t15};
return t18;
NEVER(R2);
}
// three
static int64_t fn1(Ctx *c, Str v0, Str v1, Str v2) {
(void)v0;
(void)v1;
(void)v2;
R3 t19 = {.f_sku = v0};
Pending t20; { size_t t21 = call_begin(c, S("stock::get"), &t20);
enc_R3(&tx, &t19);
call_end(t21); }
R3 t22 = {.f_sku = v1};
Pending t23; { size_t t24 = call_begin(c, S("stock::get"), &t23);
enc_R3(&tx, &t22);
call_end(t24); }
R3 t25 = {.f_sku = v2};
Pending t26; { size_t t27 = call_begin(c, S("stock::get"), &t26);
enc_R3(&tx, &t25);
call_end(t27); }
Reply t28 = call_wait(c, t20);
if (UNLIKELY(!t28.ok)) {
reply_fail(c, t28); }
O_R4 t29; { In in = {t28.value.p, t28.value.p + t28.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R4(&in, &t29))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R4 v3 = t29; (void)v3;
Reply t30 = call_wait(c, t23);
if (UNLIKELY(!t30.ok)) {
reply_fail(c, t30); }
O_R4 t31; { In in = {t30.value.p, t30.value.p + t30.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R4(&in, &t31))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R4 v4 = t31; (void)v4;
Reply t32 = call_wait(c, t26);
if (UNLIKELY(!t32.ok)) {
reply_fail(c, t32); }
O_R4 t33; { In in = {t32.value.p, t32.value.p + t32.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R4(&in, &t33))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R4 v5 = t33; (void)v5;
L_O_R4 t34 = new_L_O_R4(c, 3);
t34.p[0] = v3;
t34.p[1] = v4;
t34.p[2] = v5;
t34.n = TAKEN(t34) = 3;
L_O_R4 t35 = new_L_O_R4(c, t34.n + 1);
for (int64_t t36 = 0; t36 < t34.n; t36++) {
O_R4 v6 = t34.p[t36]; (void)v6;
R4 t37 = {.f_sku = S(""), .f_count = 0LL, .f_price = 0.0};
R4 t39 = (v6.some ? v6.v : t37);
if ((t39.f_count > 0LL)) { t35.p[t35.n] = t34.p[t36]; t35.n++; } } TAKEN(t35) = t35.n;
return t35.n;
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R2 r = fn0(c, a.f_skus); if (LIKELY(!c->err)) { out->n = 0; enc_R2(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_a, a.f_b, a.f_c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"dashboard::page", "{\"type\":\"registerfunction\",\"id\":\"dashboard::page\",\"description\":\"Everything that the page shows, in one answer\",\"request_format\":{\"type\":\"object\",\"properties\":{\"skus\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"skus\"],\"title\":\"page input\",\"x-iii-args\":[\"skus\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"rows\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"left\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"left\"],\"title\":\"Row\"}},\"low\":{\"type\":\"integer\"},\"worth\":{\"type\":\"number\"}},\"required\":[\"rows\",\"low\",\"worth\"],\"title\":\"Page\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run0, true, false, true, NULL},
  {"dashboard::three", "{\"type\":\"registerfunction\",\"id\":\"dashboard::three\",\"description\":\"Three reads that do not need each other\",\"request_format\":{\"type\":\"object\",\"properties\":{\"a\":{\"type\":\"string\"},\"b\":{\"type\":\"string\"},\"c\":{\"type\":\"string\"}},\"required\":[\"a\",\"b\",\"c\"],\"title\":\"three input\",\"x-iii-args\":[\"a\",\"b\",\"c\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_dashboard = {"dashboard", functions, 2, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_dashboard};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
