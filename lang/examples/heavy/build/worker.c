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
struct R3 { Str f_sku; };
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_count; double f_price; };
typedef struct { bool some; R4 v; } O_R4;
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v0; } u; };
typedef struct { int64_t *p; int64_t n, cap; } L_Int;
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R2 R2;
struct R2 { int64_t f_n; };
typedef struct R5 R5;
struct R5 { int64_t f_n; Str f_sku; };
typedef struct R6 R6;
struct R6 { int64_t f_n; };
typedef struct R7 R7;
struct R7 { int64_t f_n; };
typedef struct R8 R8;
struct R8 { int64_t f_n; };
typedef struct R9 R9;
struct R9 { int64_t f_n; };
typedef struct R11 R11;
struct R11 { int64_t f_n; };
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
static inline L_Int new_L_Int(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(int64_t)); *h = 0; return (L_Int){(int64_t *)(h + 1), 0, cap}; }
static inline void push_L_Int(Ctx *c, L_Int *l, int64_t v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Int m = new_L_Int(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(int64_t) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(int64_t)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_R2(In *in, R2 *v);
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`sku` is missing"); return true; }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R7(In *in, R7 *v);
static bool dec_R7(In *in, R7 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R8(In *in, R8 *v);
static bool dec_R8(In *in, R8 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_L_Int(Buf *b, const L_Int *v);
static void enc_L_Int(Buf *b, const L_Int *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Int(b, &v->p[i]); } put_c(b, ']'); }
static bool dec_R9(In *in, R9 *v);
static bool dec_R9(In *in, R9 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R11(In *in, R11 *v);
static bool dec_R11(In *in, R11 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static Table table0; // Seen
static int64_t fn0(Ctx *c, int64_t v0);
static int64_t fn1(Ctx *c, int64_t v0);
static int64_t fn2(Ctx *c, int64_t v0, Str v1);
static int64_t fn3(Ctx *c, int64_t v0);
static int64_t fn4(Ctx *c, int64_t v0);
static L_Int fn5(Ctx *c, int64_t v0);
static int64_t fn6(Ctx *c, int64_t v0);
static int64_t fn7(Ctx *c);
static Str fn8(Ctx *c, int64_t v0);

// work
static int64_t fn0(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 1LL; (void)v1;
for (int64_t t1 = 0LL, t2 = i_mul(c, v0, 1000LL, 6); t1 < t2; t1++) { int64_t v2 = t1; (void)v2;

v1 = i_rem(c, i_add(c, i_mul(c, v1, 31LL, 6), v2, 6), 1000003LL, 6);
}
return v1;
NEVER(int64_t);
}
// plain
static int64_t fn1(Ctx *c, int64_t v0) {
(void)v0;
int64_t t3 = fn0(c, v0);
return t3;
NEVER(int64_t);
}
// asks
static int64_t fn2(Ctx *c, int64_t v0, Str v1) {
(void)v0;
(void)v1;
Mark t4 = *c->rg;
int64_t t5 = fn0(c, v0);
int64_t v2 = t5; (void)v2;
region_reset(c->rg, &t4);
R3 t6 = {.f_sku = v1};
Pending t7; { size_t t8 = call_begin(c, S("stock::get"), &t7);
enc_R3(&tx, &t6);
call_end(t8); }
Reply t9 = call_wait(c, t7);
O_R4 t10; memset(&t10, 0, sizeof t10); if (t9.ok) {
O_R4 t11; { In in = {t9.value.p, t9.value.p + t9.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R4(&in, &t11))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
t10 = t11;
}
int64_t t12;
if (t9.ok && t10.some) { R4 v3 = t10.v; (void)v3; 
t12 = v3.f_count;
goto L13;
}
if (t9.ok && !t10.some) { 
t12 = -1LL;
goto L13;
}
if (!(t9.ok)) { 
t12 = -2LL;
goto L13;
}
reply_fail(c, t9);
L13:;
int64_t v4 = t12; (void)v4;
int64_t t14 = fn0(c, v0);
return i_add(c, (i_rem(c, v2, 2LL, 17) + i_rem(c, t14, 2LL, 17)), i_mul(c, v4, 10LL, 17), 17);
NEVER(int64_t);
}
// fails
static int64_t fn3(Ctx *c, int64_t v0) {
(void)v0;
int64_t t15 = fn0(c, v0);
if ((t15 >= 0LL)) {
E0 t16; t16.tag = 0; t16.u.v0.a0 = v0;
E0 *t16e = alloc(c, sizeof *t16e); *t16e = t16; c->err = 1; c->errv = t16e; { int64_t x_ = {0}; return x_; }
}
return 1LL;
NEVER(int64_t);
}
// breaks
static int64_t fn4(Ctx *c, int64_t v0) {
(void)v0;
int64_t t17 = fn0(c, v0);
L_Int t18 = new_L_Int(c, 1);
t18.p[0] = t17;
t18.n = TAKEN(t18) = 1;
L_Int v1 = t18; (void)v1;
return v1.p[idx(c, v0, v1.n, 29)];
NEVER(int64_t);
}
// big
static L_Int fn5(Ctx *c, int64_t v0) {
(void)v0;
Mark t19 = *c->rg;
int64_t t20 = fn0(c, v0);
int64_t v1 = i_rem(c, t20, 2LL, 34); (void)v1;
region_reset(c->rg, &t19);
L_Int t21 = new_L_Int(c, 1);
t21.n = TAKEN(t21) = 0;
L_Int v2 = t21; (void)v2;
int64_t t24 = 0LL, t23 = 200000LL;
if ((uint64_t)t24 <= 2147483648 && (uint64_t)t23 <= 2147483648) {
for (int64_t t22 = t24; t22 < t23; t22++) { int64_t v3 = t22; (void)v3;
int64_t t25 = (v3 + v1);
push_L_Int(c, &v2, t25);
}
} else {
for (int64_t t22 = t24; t22 < t23; t22++) { int64_t v3 = t22; (void)v3;
int64_t t26 = i_add(c, v3, v1, 36);
push_L_Int(c, &v2, t26);
}
}
return v2;
NEVER(L_Int);
}
// count
static int64_t fn6(Ctx *c, int64_t v0) {
(void)v0;
Mark t27 = *c->rg;
O_Int t28; { int64_t *at = table_get((&table0), S("n")); t28.some = at != NULL; if (at) t28.v = *at; }
int64_t t29 = 0LL;
int64_t v1 = i_add(c, (t28.some ? t28.v : t29), 1LL, 42); (void)v1;
region_reset(c->rg, &t27);
Mark t31 = *c->rg;
int64_t t32 = fn0(c, v0);
int64_t v2 = t32; (void)v2;
region_reset(c->rg, &t31);
Mark t33 = *c->rg;
{ int64_t v = v1; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), S("n"), at); }
region_reset(c->rg, &t33);
return v1;
NEVER(int64_t);
}
// ever
static int64_t fn7(Ctx *c) {
int64_t v0 = 0LL; (void)v0;
for (;;) {
if (!((v0 < 9LL))) break;
v0 = i_rem(c, i_add(c, v0, 1LL, 51), 7LL, 51);
}
return v0;
NEVER(int64_t);
}
// id
static Str fn8(Ctx *c, int64_t v0) {
(void)v0;
Mark t35 = *c->rg;
int64_t t36 = fn0(c, v0);
int64_t v1 = t36; (void)v1;
region_reset(c->rg, &t35);
Str t37 = uuid_text(c);
return t37;
NEVER(Str);
}

static void run1(Ctx *c, Str data, Buf *out) {
  R2 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R2(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn2(c, a.f_n, a.f_sku); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn3(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run4(Ctx *c, Str data, Buf *out) {
  R7 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R7(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn4(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R8 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R8(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  L_Int r = fn5(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_L_Int(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  R9 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R9(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn6(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run7(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn7(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run8(Ctx *c, Str data, Buf *out) {
  R11 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn8(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"odd\",\"message\":\"Odd\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"n\":"); enc_Int(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"heavy::plain", "{\"type\":\"registerfunction\",\"id\":\"heavy::plain\",\"description\":\"Works for n thousand turns\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"plain input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, true, NULL},
  {"heavy::asks", "{\"type\":\"registerfunction\",\"id\":\"heavy::asks\",\"description\":\"Works, asks another worker, works again\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"},\"sku\":{\"type\":\"string\"}},\"required\":[\"n\",\"sku\"],\"title\":\"asks input\",\"x-iii-args\":[\"n\",\"sku\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, true, false, true, NULL},
  {"heavy::fails", "{\"type\":\"registerfunction\",\"id\":\"heavy::fails\",\"description\":\"Works, and then cannot\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"fails input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"odd\",\"payload\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"]}}]}}", run3, false, false, true, NULL},
  {"heavy::breaks", "{\"type\":\"registerfunction\",\"id\":\"heavy::breaks\",\"description\":\"Works, and breaks\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"breaks input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run4, false, false, true, NULL},
  {"heavy::big", "{\"type\":\"registerfunction\",\"id\":\"heavy::big\",\"description\":\"A big answer\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"big input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run5, false, false, true, NULL},
  {"heavy::count", "{\"type\":\"registerfunction\",\"id\":\"heavy::count\",\"description\":\"Stays with its memory\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"count input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"heavy:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"heavy:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, false, false, false, NULL},
  {"heavy::ever", "{\"type\":\"registerfunction\",\"id\":\"heavy::ever\",\"description\":\"Ends never\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"ever input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run7, false, false, true, NULL},
  {"heavy::id", "{\"type\":\"registerfunction\",\"id\":\"heavy::id\",\"description\":\"An id\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"id input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run8, false, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_heavy = {"heavy", functions, 8, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_heavy};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
