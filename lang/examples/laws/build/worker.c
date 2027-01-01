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
struct R1 { int64_t f_count; L_Str f_tags; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R5 R5;
struct R5 { Str f_sku; int64_t f_qty; };
typedef struct R6 R6;
struct R6 { Str f_sku; int64_t f_count; double f_price; };
typedef struct { int64_t *p; int64_t n, cap; } L_Int;
typedef struct R2 R2;
struct R2 { Str f_sku; R1 f_item; };
typedef struct R3 R3;
struct R3 { Str f_sku; int64_t f_n; };
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_n; };
typedef struct R9 R9;
struct R9 { Str f_sku; };
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_L_Str(const L_Str *v); static void move_L_Str(L_Str *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_L_Str(const L_Str *v) { size_t s = 0; (void)v; s = 8 + (((size_t)v->n * sizeof(Str) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) s += size_Str(&v->p[i]); return s; }
static void move_L_Str(L_Str *v, char **at) { (void)v; (void)at; *(int64_t *)(void *)*at = v->n; Str *p = (Str *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, (size_t)v->n * sizeof(Str)); v->p = p; v->cap = v->n; *at += 8 + (((size_t)v->n * sizeof(Str) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) move_Str(&v->p[i], at); }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_L_Str(&v->f_tags); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_L_Str(&v->f_tags, at); }
static void enc_R5(Buf *b, const R5 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R5(Buf *b, const R5 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static bool dec_R2(In *in, R2 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_L_Str(In *in, L_Str *v);
static inline L_Str new_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Str){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Str(Ctx *c, L_Str *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Str m = new_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_Str(In *in, L_Str *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Str(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Str(in, &x)) return false; push_L_Str(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "tags", 4)) { if (!dec_L_Str(in, &v->f_tags)) return bad(in, "`tags`: a value of the type String[] is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`tags` is missing"); return true; }
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "item", 4)) { if (!dec_R1(in, &v->f_item)) return bad(in, "`item`: a value of the type Item is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`item` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static bool dec_R3(In *in, R3 *v);
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R9(In *in, R9 *v);
static bool dec_R9(In *in, R9 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
static Table table0; // Shelf
static Table table1; // Total
static char fn0(Ctx *c, Str v0, const R1 *v1);
static int64_t fn1(Ctx *c, Str v0, int64_t v1);
static char fn2(Ctx *c, Str v0, int64_t v1);
static char fn3(Ctx *c, Str v0);
static int64_t fn4(Ctx *c, L_Int v0);

// put
static char fn0(Ctx *c, Str v0, const R1 *v1) {
(void)v0;
(void)v1;
Mark t1 = *c->rg;
{ R1 v = (*v1); R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), v0, at); }
region_reset(c->rg, &t1);
return 0;
}
// add
static int64_t fn1(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
Mark t3 = *c->rg;
O_Int t4; { int64_t *at = table_get((&table1), v0); t4.some = at != NULL; if (at) t4.v = *at; }
int64_t t5 = 0LL;
int64_t v2 = (t4.some ? t4.v : t5); (void)v2;
region_reset(c->rg, &t3);
Mark t7 = *c->rg;
int64_t t8 = i_add(c, v2, v1, 17);
{ int64_t v = t8; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), v0, at); }
region_reset(c->rg, &t7);
return i_add(c, v2, v1, 18);
NEVER(int64_t);
}
// last
static char fn2(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
Mark t10 = *c->rg;
{ int64_t v = v1; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), v0, at); }
region_reset(c->rg, &t10);
return 0;
}
// far
static char fn3(Ctx *c, Str v0) {
(void)v0;
R5 t12 = {.f_sku = v0, .f_qty = 1LL};
Pending t13; { size_t t14 = call_begin(c, S("stock::reserve"), &t13);
enc_R5(&tx, &t12);
call_end(t14); }
Reply t15 = call_wait(c, t13);
R6 t16; memset(&t16, 0, sizeof t16); if (t15.ok) {
R6 t17; { In in = {t15.value.p, t15.value.p + t15.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &t17))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
t16 = t17;
}
if (t15.ok) { 
goto L19;
}
if (!(t15.ok)) { 
goto L19;
}
reply_fail(c, t15);
L19:;
return 0;
}
// total
static int64_t fn4(Ctx *c, L_Int v0) {
(void)v0;
int64_t t20 = 0LL;
for (int64_t t21 = 0; t21 < v0.n; t21++) {
int64_t v1 = t20; (void)v1;
int64_t v2 = v0.p[t21]; (void)v2;
t20 = i_add(c, v1, v2, 30); }
return t20;
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R2 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R2(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  char r = fn0(c, a.f_sku, &a.f_item); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R3 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R3(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_sku, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  char r = fn2(c, a.f_sku, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R9 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R9(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  char r = fn3(c, a.f_sku); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"laws::put", "{\"type\":\"registerfunction\",\"id\":\"laws::put\",\"description\":\"Sets what is there\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"item\":{\"type\":\"object\",\"properties\":{\"count\":{\"type\":\"integer\"},\"tags\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"count\",\"tags\"],\"title\":\"Item\"}},\"required\":[\"sku\",\"item\"],\"title\":\"put input\",\"x-iii-args\":[\"sku\",\"item\"]},\"response_format\":{\"type\":\"null\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"laws:Shelf\",\"place\":{\"memory\":\"Shelf\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[],\"laws\":{\"idempotent\":\"stated\"}},\"laws\":[\"idempotent\"],\"throws\":[]}}", run0, false, false, false, NULL},
  {"laws::add", "{\"type\":\"registerfunction\",\"id\":\"laws::add\",\"description\":\"Says it is idempotent, and is not\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"n\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"n\"],\"title\":\"add input\",\"x-iii-args\":[\"sku\",\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"laws:Total\",\"place\":{\"memory\":\"Total\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"laws:Total\",\"place\":{\"memory\":\"Total\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[],\"laws\":{\"idempotent\":\"stated\",\"commutative\":\"stated\"}},\"laws\":[\"idempotent\",\"commutative\"],\"throws\":[]}}", run1, false, false, false, NULL},
  {"laws::last", "{\"type\":\"registerfunction\",\"id\":\"laws::last\",\"description\":\"Not in any order\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"n\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"n\"],\"title\":\"last input\",\"x-iii-args\":[\"sku\",\"n\"]},\"response_format\":{\"type\":\"null\"},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"laws:Total\",\"place\":{\"memory\":\"Total\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[],\"laws\":{\"commutative\":\"stated\"}},\"laws\":[\"commutative\"],\"throws\":[]}}", run2, false, false, false, NULL},
  {"laws::far", "{\"type\":\"registerfunction\",\"id\":\"laws::far\",\"description\":\"Elsewhere\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"],\"title\":\"far input\",\"x-iii-args\":[\"sku\"]},\"response_format\":{\"type\":\"null\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[],\"laws\":{\"idempotent\":\"stated\"}},\"laws\":[\"idempotent\"],\"throws\":[]}}", run3, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_laws = {"laws", functions, 4, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_laws};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
