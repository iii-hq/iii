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
struct R1 { Str f_sku; };
typedef struct R2 R2;
struct R2 { Str f_sku; int64_t f_count; };
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_more; };
typedef struct R6 R6;
struct R6 { Str f_sku; double f_price; int64_t f_qty; };
typedef struct R6 R6;
typedef struct { R6 *p; int64_t n, cap; } L_R6;
typedef struct R7 R7;
struct R7 { L_R6 f_lines; };
typedef struct R8 R8;
struct R8 { double f_total; double f_discount; int64_t f_lines; };
typedef struct R3 R3;
struct R3 { Str f_sku; int64_t f_more; };
typedef struct R5 R5;
struct R5 { Str f_sku; int64_t f_more; };
typedef struct R9 R9;
struct R9 { Str f_sku; };
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_c(b, '}'); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static void enc_R2(Buf *b, const R2 *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"count\":"); enc_Int(b, &v->f_count); put_c(b, '}'); }
static void enc_R4(Buf *b, const R4 *v);
static void enc_R4(Buf *b, const R4 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"more\":"); enc_Int(b, &v->f_more); put_c(b, '}'); }
static inline L_R6 new_L_R6(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R6)); *h = 0; return (L_R6){(R6 *)(h + 1), 0, cap}; }
static inline void push_L_R6(Ctx *c, L_R6 *l, R6 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R6 m = new_L_R6(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R6) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R6)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R7(Buf *b, const R7 *v);
static void enc_L_R6(Buf *b, const L_R6 *v);
static void enc_R6(Buf *b, const R6 *v);
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_R6(Buf *b, const R6 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"price\":"); enc_Float(b, &v->f_price); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_c(b, '}'); }
static void enc_L_R6(Buf *b, const L_R6 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R6(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R7(Buf *b, const R7 *v) {  put_lit(b, "{\"lines\":"); enc_L_R6(b, &v->f_lines); put_c(b, '}'); }
static bool dec_R8(In *in, R8 *v);
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R8(In *in, R8 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Float(in, &v->f_total)) return bad(in, "`total`: a value of the type Float is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "lines", 5)) { if (!dec_Int(in, &v->f_lines)) return bad(in, "`lines`: a value of the type Int is needed"); seen |= 1ull << 2; continue; } break;
    case 8: if (!memcmp(k.p, "discount", 8)) { if (!dec_Float(in, &v->f_discount)) return bad(in, "`discount`: a value of the type Float is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`total` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`discount` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`lines` is missing"); return true; }
static bool dec_R3(In *in, R3 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "more", 4)) { if (!dec_Int(in, &v->f_more)) return bad(in, "`more`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`more` is missing"); return true; }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "more", 4)) { if (!dec_Int(in, &v->f_more)) return bad(in, "`more`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`more` is missing"); return true; }
static bool dec_R9(In *in, R9 *v);
static bool dec_R9(In *in, R9 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static int64_t fn0(Ctx *c, Str v0, int64_t v1);
static int64_t fn1(Ctx *c, Str v0, int64_t v1);
static double fn2(Ctx *c, Str v0);

// slow_add
static int64_t fn0(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
R1 t1 = {.f_sku = v0};
Pending t2; { size_t t3 = call_begin(c, S("pystock::get"), &t2);
enc_R1(&tx, &t1);
call_end(t3); }
Reply t4 = call_wait(c, t2);
if (UNLIKELY(!t4.ok)) {
reply_fail(c, t4); }
int64_t t5; { In in = {t4.value.p, t4.value.p + t4.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Int(&in, &t5))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
int64_t v2 = t5; (void)v2;
int64_t t6 = i_add(c, v2, v1, 4);
R2 t7 = {.f_sku = v0, .f_count = t6};
Pending t8; { size_t t9 = call_begin(c, S("pystock::put"), &t8);
enc_R2(&tx, &t7);
call_end(t9); }
Reply t10 = call_wait(c, t8);
if (UNLIKELY(!t10.ok)) {
reply_fail(c, t10); }
return i_add(c, v2, v1, 5);
NEVER(int64_t);
}
// add
static int64_t fn1(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
R4 t11 = {.f_sku = v0, .f_more = v1};
Pending t12; { size_t t13 = call_begin(c, S("pystock::add"), &t12);
enc_R4(&tx, &t11);
call_end(t13); }
Reply t14 = call_wait(c, t12);
if (UNLIKELY(!t14.ok)) {
reply_fail(c, t14); }
int64_t t15; { In in = {t14.value.p, t14.value.p + t14.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Int(&in, &t15))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t15;
NEVER(int64_t);
}
// total
static double fn2(Ctx *c, Str v0) {
(void)v0;
R1 t16 = {.f_sku = v0};
Pending t17; { size_t t18 = call_begin(c, S("pystock::get"), &t17);
enc_R1(&tx, &t16);
call_end(t18); }
Reply t19 = call_wait(c, t17);
if (UNLIKELY(!t19.ok)) {
reply_fail(c, t19); }
int64_t t20; { In in = {t19.value.p, t19.value.p + t19.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Int(&in, &t20))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
int64_t v1 = t20; (void)v1;
R6 t21 = {.f_sku = v0, .f_price = 2.5, .f_qty = v1};
L_R6 t22 = new_L_R6(c, 1);
t22.p[0] = t21;
t22.n = TAKEN(t22) = 1;
R7 t23 = {.f_lines = t22};
Pending t24; { size_t t25 = call_begin(c, S("kquote::quote"), &t24);
enc_R7(&tx, &t23);
call_end(t25); }
Reply t26 = call_wait(c, t24);
if (UNLIKELY(!t26.ok)) {
reply_fail(c, t26); }
R8 t27; { In in = {t26.value.p, t26.value.p + t26.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R8(&in, &t27))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t27.f_total;
NEVER(double);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R3 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R3(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn0(c, a.f_sku, a.f_more); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_sku, a.f_more); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R9 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R9(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  double r = fn2(c, a.f_sku); if (LIKELY(!c->err)) { out->n = 0; enc_Float(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"mixed::slow_add", "{\"type\":\"registerfunction\",\"id\":\"mixed::slow_add\",\"description\":\"Reads, then writes: two at once can lose one\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"more\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"more\"],\"title\":\"slow_add input\",\"x-iii-args\":[\"sku\",\"more\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"pystock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"pystock:Count\",\"place\":{\"memory\":\"count\"},\"from\":{\"function\":\"pystock::get\",\"grade\":\"declared\"}},{\"kind\":\"call\",\"function\":\"pystock::put\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"pystock:Count\",\"place\":{\"memory\":\"count\"},\"from\":{\"function\":\"pystock::put\",\"grade\":\"declared\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run0, true, false, true, NULL},
  {"mixed::add", "{\"type\":\"registerfunction\",\"id\":\"mixed::add\",\"description\":\"The worker in Python adds by itself\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"more\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"more\"],\"title\":\"add input\",\"x-iii-args\":[\"sku\",\"more\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"pystock::add\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"pystock:Count\",\"place\":{\"memory\":\"count\"},\"from\":{\"function\":\"pystock::add\",\"grade\":\"declared\"}},{\"kind\":\"write\",\"name\":\"pystock:Count\",\"place\":{\"memory\":\"count\"},\"from\":{\"function\":\"pystock::add\",\"grade\":\"declared\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, true, false, true, NULL},
  {"mixed::total", "{\"type\":\"registerfunction\",\"id\":\"mixed::total\",\"description\":\"What two of them cost, from a worker in Kova and one in Python\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"total input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"number\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"pystock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"pystock:Count\",\"place\":{\"memory\":\"count\"},\"from\":{\"function\":\"pystock::get\",\"grade\":\"declared\"}},{\"kind\":\"call\",\"function\":\"kquote::quote\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_mixed = {"mixed", functions, 3, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_mixed};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
