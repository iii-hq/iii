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
struct R1 { Str f_sku; int64_t f_count; double f_price; };
typedef struct { bool some; R1 v; } O_R1;
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { Str a0; } v0; struct { Str a0; int64_t a1; } v1; } u; };
typedef struct R3 R3;
struct R3 { R1 f_item; };
typedef struct R4 R4;
struct R4 { Str f_sku; };
typedef struct R5 R5;
struct R5 { Str f_sku; int64_t f_qty; };
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_sku); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_sku, at); }
static bool dec_R3(In *in, R3 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "item", 4)) { if (!dec_R1(in, &v->f_item)) return bad(in, "`item`: a value of the type Item is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`item` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static void enc_O_R1(Buf *b, const O_R1 *v);
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"count\":"); enc_Int(b, &v->f_count); put_lit(b, ",\"price\":"); enc_Float(b, &v->f_price); put_c(b, '}'); }
static void enc_O_R1(Buf *b, const O_R1 *v) { if (v->some) enc_R1(b, &v->v); else put_lit(b, "null"); }
static bool dec_R5(In *in, R5 *v);
static bool dec_N1(In *in, int64_t *v);
static bool fn0(Ctx *c, int64_t v0);
static bool dec_N1(In *in, int64_t *v) { if (!dec_Int(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn0(&c, *v)) || bad(in, "this is no Quantity: `it > 0` is not true"); }
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_N1(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Quantity is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`qty` is missing"); return true; }
static Table table0; // Stock
static bool fn0(Ctx *c, int64_t v0);
static char fn1(Ctx *c, const R1 *v0);
static O_R1 fn2(Ctx *c, Str v0);
static R1 fn3(Ctx *c, Str v0, int64_t v1);

// (rule Quantity)
static bool fn0(Ctx *c, int64_t v0) {
(void)v0;
return (v0 > 0LL);
NEVER(bool);
}
// put
static char fn1(Ctx *c, const R1 *v0) {
(void)v0;
Mark t1 = *c->rg;
{ R1 v = (*v0); R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), (*v0).f_sku, at); }
region_reset(c->rg, &t1);
return 0;
}
// get
static O_R1 fn2(Ctx *c, Str v0) {
(void)v0;
O_R1 t3; { R1 *at = table_get((&table0), v0); t3.some = at != NULL; if (at) t3.v = *at; }
return t3;
NEVER(O_R1);
}
// reserve
static R1 fn3(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
O_R1 t4; { R1 *at = table_get((&table0), v0); t4.some = at != NULL; if (at) t4.v = *at; }
R1 t5;
if (t4.some) { R1 v2 = t4.v; (void)v2; 
t5 = v2;
goto L6;
}
if (!t4.some) { 
E0 t7; t7.tag = 0; t7.u.v0.a0 = v0;
E0 *t7e = alloc(c, sizeof *t7e); *t7e = t7; c->err = 1; c->errv = t7e; { R1 x_ = {0}; return x_; }
}
__builtin_unreachable();
L6:;
R1 v3 = t5; (void)v3;
if ((v3.f_count < v1)) {
E0 t8; t8.tag = 1; t8.u.v1.a0 = v0; t8.u.v1.a1 = v3.f_count;
E0 *t8e = alloc(c, sizeof *t8e); *t8e = t8; c->err = 1; c->errv = t8e; { R1 x_ = {0}; return x_; }
}
int64_t t9 = i_sub(c, v3.f_count, v1, 41);
R1 t10 = {.f_count = t9, .f_sku = v3.f_sku, .f_price = v3.f_price};
R1 v4 = t10; (void)v4;
Mark t11 = *c->rg;
{ R1 v = v4; R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), v0, at); }
region_reset(c->rg, &t11);
return v4;
NEVER(R1);
}

static void run1(Ctx *c, Str data, Buf *out) {
  R3 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R3(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  char r = fn1(c, &a.f_item); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  O_R1 r = fn2(c, a.f_sku); if (LIKELY(!c->err)) { out->n = 0; enc_O_R1(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R1 r = fn3(c, a.f_sku, a.f_qty); if (LIKELY(!c->err)) { out->n = 0; enc_R1(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"unknown_sku\",\"message\":\"UnknownSku\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"out_of_stock\",\"message\":\"OutOfStock\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v1.a0); put_lit(b, ",\"left\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"stock::put", "{\"type\":\"registerfunction\",\"id\":\"stock::put\",\"description\":\"Set what is on the shelf\",\"request_format\":{\"type\":\"object\",\"properties\":{\"item\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\",\"title\":\"Sku\"},\"count\":{\"type\":\"integer\"},\"price\":{\"type\":\"number\"}},\"required\":[\"sku\",\"count\",\"price\"],\"title\":\"Item\"}},\"required\":[\"item\"],\"title\":\"put input\",\"x-iii-args\":[\"item\"]},\"response_format\":{\"type\":\"null\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, false, NULL},
  {"stock::get", "{\"type\":\"registerfunction\",\"id\":\"stock::get\",\"description\":\"One item, if there is one\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\",\"title\":\"Sku\"}},\"required\":[\"sku\"],\"title\":\"get input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":[\"object\",\"null\"],\"properties\":{\"sku\":{\"type\":\"string\",\"title\":\"Sku\"},\"count\":{\"type\":\"integer\"},\"price\":{\"type\":\"number\"}},\"required\":[\"sku\",\"count\",\"price\"],\"title\":\"Item\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, false, false, false, NULL},
  {"stock::reserve", "{\"type\":\"registerfunction\",\"id\":\"stock::reserve\",\"description\":\"Take items off the shelf\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\",\"title\":\"Sku\"},\"qty\":{\"type\":\"integer\",\"title\":\"Quantity\",\"minimum\":1,\"x-iii-rule\":\"it > 0\"}},\"required\":[\"sku\",\"qty\"],\"title\":\"reserve input\",\"x-iii-args\":[\"sku\",\"qty\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\",\"title\":\"Sku\"},\"count\":{\"type\":\"integer\"},\"price\":{\"type\":\"number\"}},\"required\":[\"sku\",\"count\",\"price\"],\"title\":\"Item\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"unknown_sku\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"]}},{\"code\":\"out_of_stock\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"left\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"left\"]}}]}}", run3, false, false, false, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_stock = {"stock", functions, 3, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_stock};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
