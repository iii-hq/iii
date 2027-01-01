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
typedef struct { uint8_t *p; int64_t n, cap; } L_Bool;
typedef struct R1 R1;
struct R1 { int64_t f_n; };
typedef struct R2 R2;
struct R2 { int64_t f_size; int64_t f_limit; };
static inline L_Bool new_L_Bool(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + ((size_t)(cap) + 7) / 8); *h = 0; return (L_Bool){(uint8_t *)(h + 1), 0, cap}; }
static inline void push_L_Bool(Ctx *c, L_Bool *l, bool v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Bool m = new_L_Bool(c, l->n < 4 ? 8 : ((size_t)(l->n) + 7) / 8 < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, ((size_t)(l->n) + 7) / 8); m.n = l->n; *l = m; }
  bit_put(l->p, l->n, v); l->n++; TAKEN(*l) = l->n;
}
static bool dec_R1(In *in, R1 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static bool dec_R2(In *in, R2 *v);
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "size", 4)) { if (!dec_Int(in, &v->f_size)) return bad(in, "`size`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "limit", 5)) { if (!dec_Int(in, &v->f_limit)) return bad(in, "`limit`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`size` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`limit` is missing"); return true; }
static int64_t fn0(Ctx *c, int64_t v0);
static int64_t fn1(Ctx *c, int64_t v0, int64_t v1);

// sieve
static int64_t fn0(Ctx *c, int64_t v0) {
(void)v0;
bool t1 = false;
if (v0 < 0 || v0 > (1ll << 40)) iii_trap(c, "a list can not have this length", 6); L_Bool t2 = new_L_Bool(c, v0 + 1); memset(t2.p, t1 ? 255 : 0, (size_t)(v0 + 8) / 8); t2.n = TAKEN(t2) = v0;
L_Bool v1 = t2; (void)v1;
int64_t v2 = 0LL; (void)v2;
for (int64_t t3 = 2LL, t4 = v0; t3 < t4; t3++) { int64_t v3 = t3; (void)v3;

if (!(bit_at(v1.p, idx(c, v3, v1.n, 9)))) {
v2 = i_add(c, v2, 1LL, 10);
int64_t v4 = i_mul(c, v3, v3, 11); (void)v4;
for (;;) {
if (!((v4 < v0))) break;
bit_put(v1.p, idx(c, v4, v1.n, 13), true);
v4 = i_add(c, v4, v3, 14);
}
}
}
return v2;
NEVER(int64_t);
}
// mandel
static int64_t fn1(Ctx *c, int64_t v0, int64_t v1) {
(void)v0;
(void)v1;
int64_t v2 = 0LL; (void)v2;
for (int64_t t5 = 0LL, t6 = v0; t5 < t6; t5++) { int64_t v3 = t5; (void)v3;

for (int64_t t7 = 0LL, t8 = v0; t7 < t8; t7++) { int64_t v4 = t7; (void)v4;

double v5 = (((3.0 * ((double)v4)) / ((double)v0)) - 2.0); (void)v5;
double v6 = (((2.0 * ((double)v3)) / ((double)v0)) - 1.0); (void)v6;
double v7 = 0.0; (void)v7;
double v8 = 0.0; (void)v8;
int64_t v9 = 0LL; (void)v9;
for (;;) {
if (!(((v9 < v1) && (((v7 * v7) + (v8 * v8)) <= 4.0)))) break;
double v10 = (((v7 * v7) - (v8 * v8)) + v5); (void)v10;
v8 = (((2.0 * v7) * v8) + v6);
v7 = v10;
v9 = i_add(c, v9, 1LL, 37);
}
if ((v9 == v1)) {
v2 = i_add(c, v2, 1LL, 39);
}
}
}
return v2;
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R1 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R1(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn0(c, a.f_n); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R2 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R2(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_size, a.f_limit); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"crunch::sieve", "{\"type\":\"registerfunction\",\"id\":\"crunch::sieve\",\"description\":\"How many primes are below n\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"sieve input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[],\"laws\":{\"idempotent\":\"compiled\",\"deterministic\":\"compiled\"}},\"laws\":[\"idempotent\",\"deterministic\"],\"throws\":[]}}", run0, false, false, true, NULL},
  {"crunch::mandel", "{\"type\":\"registerfunction\",\"id\":\"crunch::mandel\",\"description\":\"Points of the Mandelbrot set on a grid\",\"request_format\":{\"type\":\"object\",\"properties\":{\"size\":{\"type\":\"integer\"},\"limit\":{\"type\":\"integer\"}},\"required\":[\"size\",\"limit\"],\"title\":\"mandel input\",\"x-iii-args\":[\"size\",\"limit\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_crunch = {"crunch", functions, 2, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_crunch};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
