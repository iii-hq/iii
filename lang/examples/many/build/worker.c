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
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v1; } u; };
typedef struct { int64_t *p; int64_t n, cap; } L_Int;
typedef struct { bool some; Str v; } O_Str;
typedef struct R3 R3;
struct R3 { L_Int f_items; O_Str f_next; };
typedef struct E1 E1;
struct E1 { int32_t tag; union { char none; struct { int64_t a0; struct E1 * a1; struct E1 * a2; } v1; } u; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R1 R1;
typedef struct { R1 *p; int64_t n, cap; } L_R1;
typedef struct R1 R1;
struct R1 { Str f_name; L_R1 f_kids; };
typedef struct R4 R4;
struct R4 { int64_t f_n; };
typedef struct R6 R6;
struct R6 { R3 f_p; };
typedef struct R7 R7;
struct R7 { int64_t f_n; };
typedef struct R12 R12;
struct R12 { R1 f_p; };
static inline L_Int new_L_Int(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(int64_t)); *h = 0; return (L_Int){(int64_t *)(h + 1), 0, cap}; }
static inline void push_L_Int(Ctx *c, L_Int *l, int64_t v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Int m = new_L_Int(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(int64_t) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(int64_t)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static const E1 units_E1[] = { {.tag = 0}, {.tag = 1} };
static inline bool unit_E1(int32_t t) { return t == 0; }
static bool dec_R4(In *in, R4 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_R3(Buf *b, const R3 *v);
static void enc_L_Int(Buf *b, const L_Int *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_L_Int(Buf *b, const L_Int *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Int(b, &v->p[i]); } put_c(b, ']'); }
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R3(Buf *b, const R3 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"items\":"); enc_L_Int(b, &v->f_items); if (v->f_next.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"next\":"); enc_Str(b, &v->f_next.v); } put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_R3(In *in, R3 *v);
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_L_Int(In *in, L_Int *v);
static bool dec_L_Int(In *in, L_Int *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Int(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { int64_t x; if (!dec_Int(in, &x)) return false; push_L_Int(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R3(In *in, R3 *v) { v->f_next.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "next", 4)) { if (!dec_O_Str(in, &v->f_next)) return bad(in, "`next`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "items", 5)) { if (!dec_L_Int(in, &v->f_items)) return bad(in, "`items`: a value of the type Int[] is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`items` is missing"); return true; }
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "p", 1)) { if (!dec_R3(in, &v->f_p)) return bad(in, "`p`: a value of the type Page<Int> is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`p` is missing"); return true; }
static bool dec_R7(In *in, R7 *v);
static bool dec_R7(In *in, R7 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_E1(Buf *b, const E1 *v);
static void enc_E1(Buf *b, const E1 *v) { switch (v->tag) {
  case 0: put_lit(b, "\"Leaf\""); break;
  case 1: put_lit(b, "{\"Node\":"); put_c(b, '['); enc_Int(b, &(*v).u.v1.a0); put_c(b, ','); enc_E1(b, &(*(*v).u.v1.a1)); put_c(b, ','); enc_E1(b, &(*(*v).u.v1.a2)); put_c(b, ']'); put_c(b, '}'); break;
  } }
static bool dec_R12(In *in, R12 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_L_R1(In *in, L_R1 *v);
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_R1(In *in, L_R1 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_R1(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { R1 x; if (!dec_R1(in, &x)) return false; push_L_R1(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "kids", 4)) { if (!dec_L_R1(in, &v->f_kids)) return bad(in, "`kids`: a value of the type Person[] is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`name` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`kids` is missing"); return true; }
static bool dec_R12(In *in, R12 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "p", 1)) { if (!dec_R1(in, &v->f_p)) return bad(in, "`p`: a value of the type Person is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`p` is missing"); return true; }
static Table table0; // Log
static int64_t fn0(Ctx *c, int64_t v0);
static R3 fn1(Ctx *c, int64_t v0);
static int64_t fn2(Ctx *c, const R3 *v0);
static E1 fn3(Ctx *c, int64_t v0);
static int64_t fn4(Ctx *c, Str v0);
static int64_t fn5(Ctx *c, int64_t v0);
static int64_t fn6(Ctx *c);
static int64_t fn7(Ctx *c, const R1 *v0);
static int64_t fn8(Ctx *c, const R1 *v0);
static int64_t fn9(Ctx *c, L_Int v0, int64_t v1);
typedef struct { int64_t out; } t25env;
static void t25f(Ctx *c, void *env_, int64_t i_) { t25env *env = env_; (void)i_; (void)env; 
int64_t t26 = fn4(c, S("close"));
env->out = t26; return;
}

// risky
static int64_t fn0(Ctx *c, int64_t v0) {
(void)v0;
if ((v0 > 2LL)) {
E0 t1; t1.tag = 1; t1.u.v1.a0 = v0;
E0 *t1e = alloc(c, sizeof *t1e); *t1e = t1; c->err = 1; c->errv = t1e; { int64_t x_ = {0}; return x_; }
}
return v0;
NEVER(int64_t);
}
// page
static R3 fn1(Ctx *c, int64_t v0) {
(void)v0;
int64_t t2 = i_add(c, v0, 1LL, 52);
L_Int t3 = new_L_Int(c, 2);
t3.p[0] = v0;
t3.p[1] = t2;
t3.n = TAKEN(t3) = 2;
O_Str t4 = (O_Str){0};
R3 t5 = {.f_items = t3, .f_next = t4};
return t5;
NEVER(R3);
}
// sum
static int64_t fn2(Ctx *c, const R3 *v0) {
(void)v0;
int64_t t6 = fn9(c, (*v0).f_items, 0LL);
return t6;
NEVER(int64_t);
}
// tree
static E1 fn3(Ctx *c, int64_t v0) {
(void)v0;
bool t7 = (v0 == 0LL);
E1 t8;
if (t7 == true) { 
E1 t10; t10.tag = 0;
t8 = t10;
goto L9;
}
if (t7 == false) { 
int64_t t11 = i_sub(c, v0, 1LL, 94);
E1 t12 = fn3(c, t11);
E1 t13; t13.tag = 0;
E1 t14; t14.tag = 1; t14.u.v1.a0 = v0; if (unit_E1(t12.tag)) t14.u.v1.a1 = (E1 *)&units_E1[t12.tag]; else { E1 *b = alloc(c, sizeof *b); *b = t12; t14.u.v1.a1 = b; } if (unit_E1(t13.tag)) t14.u.v1.a2 = (E1 *)&units_E1[t13.tag]; else { E1 *b = alloc(c, sizeof *b); *b = t13; t14.u.v1.a2 = b; }
t8 = t14;
goto L9;
}
__builtin_unreachable();
L9:;
return t8;
NEVER(E1);
}
// note
static int64_t fn4(Ctx *c, Str v0) {
(void)v0;
Mark t15 = *c->rg;
O_Int t16; { int64_t *at = table_get((&table0), v0); t16.some = at != NULL; if (at) t16.v = *at; }
int64_t t17 = 0LL;
int64_t t19 = i_add(c, (t16.some ? t16.v : t17), 1LL, 95);
{ int64_t v = t19; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), v0, at); }
region_reset(c->rg, &t15);
return 1LL;
NEVER(int64_t);
}
// bad
static int64_t fn5(Ctx *c, int64_t v0) {
(void)v0;
if ((v0 == 1LL)) {
E0 t21; t21.tag = 1; t21.u.v1.a0 = v0;
E0 *t21e = alloc(c, sizeof *t21e); *t21e = t21; c->err = 1; c->errv = t21e; { int64_t x_ = {0}; return x_; }
}
return v0;
NEVER(int64_t);
}
static int64_t fn6_in(Ctx *c);
static int64_t fn6(Ctx *c) { Clean *was = c->clean; int64_t r = fn6_in(c); clean_to(c, was); return r; }
// use_it
static int64_t fn6_in(Ctx *c) {
int64_t t22; memset(&t22, 0, sizeof t22); (void)t22;
Clean *t22w = c->clean;
int64_t t24 = fn4(c, S("open"));
int64_t v1 = t24; (void)v1;
t25env *t25e = alloc(c, sizeof *t25e); *t25e = (t25env){.out = {0}}; clean_later(c, t25f, t25e);
int64_t v2 = v1; (void)v2;
int64_t t27; memset(&t27, 0, sizeof t27); (void)t27;
int64_t t29 = fn5(c, v2);
if (UNLIKELY(c->err)) { goto L28; }
t27 = t29; goto L28;
L28:;
if (UNLIKELY(c->err)) { goto L23; }
t22 = t27; goto L23;
L23:;
clean_to(c, t22w);
if (UNLIKELY(c->err)) { int64_t x_ = {0}; return x_; }
int64_t v3 = t22; (void)v3;
return v3;
NEVER(int64_t);
}
// size
static int64_t fn7(Ctx *c, const R1 *v0) {
(void)v0;
int64_t t30 = 1LL;
for (int64_t t31 = 0; t31 < (*v0).f_kids.n; t31++) {
int64_t v1 = t30; (void)v1;
R1 v2 = (*v0).f_kids.p[t31]; (void)v2;
int64_t t32 = fn7(c, &v2);
t30 = i_add(c, v1, t32, 121); }
return t30;
NEVER(int64_t);
}
// kin
static int64_t fn8(Ctx *c, const R1 *v0) {
(void)v0;
int64_t t33 = fn7(c, &(*v0));
return t33;
NEVER(int64_t);
}
// total<Int>
static int64_t fn9(Ctx *c, L_Int v0, int64_t v1) {
(void)v0;
(void)v1;
int64_t t34 = v1;
for (int64_t t35 = 0; t35 < v0.n; t35++) {
int64_t v2 = t34; (void)v2;
int64_t v3 = v0.p[t35]; (void)v3;
t34 = i_add(c, v2, v3, 18); }
return t34;
NEVER(int64_t);
}

static void run1(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R3 r = fn1(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_R3(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn2(c, &a.f_p); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R7 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R7(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  E1 r = fn3(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_E1(out, &r); }
}
static void run8(Ctx *c, Str data, Buf *out) {
  R12 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R12(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn8(c, &a.f_p); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"bad1\",\"message\":\"Bad1\"");  put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"worse\",\"message\":\"Worse\""); put_lit(b, ",\"details\":"); enc_Int(b, &(*v).u.v1.a0); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"many::page", "{\"type\":\"registerfunction\",\"id\":\"many::page\",\"description\":\"A page of numbers\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"page input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}},\"next\":{\"type\":\"string\"}},\"required\":[\"items\"],\"title\":\"PageOfInt\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, true, NULL},
  {"many::sum", "{\"type\":\"registerfunction\",\"id\":\"many::sum\",\"description\":\"Takes one\",\"request_format\":{\"type\":\"object\",\"properties\":{\"p\":{\"type\":\"object\",\"properties\":{\"items\":{\"type\":\"array\",\"items\":{\"type\":\"integer\"}},\"next\":{\"type\":\"string\"}},\"required\":[\"items\"],\"title\":\"PageOfInt\"}},\"required\":[\"p\"],\"title\":\"sum input\",\"x-iii-args\":[\"p\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, false, false, true, NULL},
  {"many::tree", "{\"type\":\"registerfunction\",\"id\":\"many::tree\",\"description\":\"Gives a tree\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"tree input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"title\":\"TreeOfInt\",\"oneOf\":[{\"const\":\"Leaf\"},{\"type\":\"object\",\"properties\":{\"Node\":{\"type\":\"array\",\"items\":[{\"type\":\"integer\"},{\"title\":\"TreeOfInt\"},{\"title\":\"TreeOfInt\"}]}},\"required\":[\"Node\"]}]},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, false, false, true, NULL},
  {"many::kin", "{\"type\":\"registerfunction\",\"id\":\"many::kin\",\"description\":\"How many\",\"request_format\":{\"type\":\"object\",\"properties\":{\"p\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"kids\":{\"type\":\"array\",\"items\":{\"title\":\"Person\",\"type\":\"object\"}}},\"required\":[\"name\",\"kids\"],\"title\":\"Person\"}},\"required\":[\"p\"],\"title\":\"kin input\",\"x-iii-args\":[\"p\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run8, false, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_many = {"many", functions, 4, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_many};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
