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
typedef struct R2 R2;
struct R2 { Str f_sku; int64_t f_count; double f_price; };
typedef struct R1 R1;
struct R1 { Str f_sku; };
typedef struct { bool some; R2 v; } O_R2;
typedef struct R3 R3;
struct R3 { R2 f_item; };
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_more; };
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_c(b, '}'); }
static bool dec_O_R2(In *in, O_R2 *v);
static bool dec_R2(In *in, R2 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static bool dec_O_R2(In *in, O_R2 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R2(in, &v->v); }
static void enc_R3(Buf *b, const R3 *v);
static void enc_R2(Buf *b, const R2 *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"count\":"); enc_Int(b, &v->f_count); put_lit(b, ",\"price\":"); enc_Float(b, &v->f_price); put_c(b, '}'); }
static void enc_R3(Buf *b, const R3 *v) {  put_lit(b, "{\"item\":"); enc_R2(b, &v->f_item); put_c(b, '}'); }
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "more", 4)) { if (!dec_Int(in, &v->f_more)) return bad(in, "`more`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`more` is missing"); return true; }
static int64_t fn0(Ctx *c, Str v0, int64_t v1);

// add
static int64_t fn0(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
R1 t1 = {.f_sku = v0};
Pending t2; { size_t t3 = call_begin(c, S("stock::get"), &t2);
enc_R1(&tx, &t1);
call_end(t3); }
Reply t4 = call_wait(c, t2);
if (UNLIKELY(!t4.ok)) {
reply_fail(c, t4); }
O_R2 t5; { In in = {t4.value.p, t4.value.p + t4.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_O_R2(&in, &t5))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R2 t6 = {.f_sku = v0, .f_count = 0LL, .f_price = 1.0};
R2 v2 = (t5.some ? t5.v : t6); (void)v2;
int64_t t8 = i_add(c, v2.f_count, v1, 5);
R2 t9 = {.f_sku = v0, .f_count = t8, .f_price = v2.f_price};
R3 t10 = {.f_item = t9};
Pending t11; { size_t t12 = call_begin(c, S("stock::put"), &t11);
enc_R3(&tx, &t10);
call_end(t12); }
Reply t13 = call_wait(c, t11);
if (UNLIKELY(!t13.ok)) {
reply_fail(c, t13); }
return i_add(c, v2.f_count, v1, 6);
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn0(c, a.f_sku, a.f_more); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"refill::add", "{\"type\":\"registerfunction\",\"id\":\"refill::add\",\"description\":\"Adds items to what is on the shelf\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"more\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"more\"],\"title\":\"add input\",\"x-iii-args\":[\"sku\",\"more\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::get\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::get\",\"grade\":\"confirmed\"}},{\"kind\":\"call\",\"function\":\"stock::put\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::put\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run0, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_refill = {"refill", functions, 1, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_refill};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
