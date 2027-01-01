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
struct R1 { int64_t f_x; Str f_name; };
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v0; } u; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R2 R2;
struct R2 { int64_t f_n; };
typedef struct R5 R5;
struct R5 { int64_t f_at; };
typedef struct R6 R6;
struct R6 { StreamP f_xs; };
typedef struct R7 R7;
struct R7 { StreamP f_xs; };
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"x\":"); enc_Int(b, &v->f_x); put_lit(b, ",\"name\":"); enc_Str(b, &v->f_name); put_c(b, '}'); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_R2(In *in, R2 *v);
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static void enc_Stream(Buf *b, const StreamP *v);
static void enc_Stream(Buf *b, const StreamP *v) { put_stream(b, *v); }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "at", 2)) { if (!dec_Int(in, &v->f_at)) return bad(in, "`at`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`at` is missing"); return true; }
static bool dec_R6(In *in, R6 *v);
static bool dec_Stream(In *in, StreamP *v);
static bool dec_Stream(In *in, StreamP *v) { return get_stream(in, v); }
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "xs", 2)) { if (!dec_Stream(in, &v->f_xs)) return bad(in, "`xs`: a value of the type Stream<Int> is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`xs` is missing"); return true; }
static bool dec_R7(In *in, R7 *v);
static bool dec_R7(In *in, R7 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "xs", 2)) { if (!dec_Stream(in, &v->f_xs)) return bad(in, "`xs`: a value of the type Stream<Int> is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`xs` is missing"); return true; }
static Table table0; // Seen
static StreamP fn0(Ctx *c, int64_t v0);
static StreamP fn1(Ctx *c);
static int64_t fn2(Ctx *c, int64_t v0);
static StreamP fn3(Ctx *c, int64_t v0);
static StreamP fn4(Ctx *c, StreamP v0);
static int64_t fn5(Ctx *c, StreamP v0);
static int64_t fn6(Ctx *c);
static int64_t fn7(Ctx *c);
typedef struct { char out; int64_t v0; } t1env;
static void t1f(Ctx *c, void *env_, int64_t i_) { t1env *env = env_; (void)i_; (void)env; int64_t v0 = env->v0; (void)v0;

Region *t2 = c->rg;
for (int64_t t3 = 0LL, t4 = v0; t3 < t4; t3++) { int64_t v1 = t3; (void)v1;

step(c, t2);
Mark t5 = *c->rg;
int64_t t6 = (v1 + 1LL);
{ int64_t v = t6; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), S("made"), at); }
region_reset(c->rg, &t5);
{ Buf *t8 = yield_begin(c); enc_Int(t8, &v1); yield_end(c); }
}
step_end(c, t2);
}
typedef struct { char out; } t11env;
static void t11f(Ctx *c, void *env_, int64_t i_) { t11env *env = env_; (void)i_; (void)env; 
{ int64_t v = 1LL; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), S("closed"), at); }
env->out = 0; return;
}
typedef struct { char out; } t9env;
static void t9f(Ctx *c, void *env_, int64_t i_) { t9env *env = env_; (void)i_; (void)env; 
int64_t t10 = fn2(c, 1LL);
int64_t v0 = t10; (void)v0;
t11env *t11e = alloc(c, sizeof *t11e); *t11e = (t11env){.out = {0}}; clean_later(c, t11f, t11e);
int64_t v1 = 0LL; (void)v1;
Region *t13 = c->rg;
for (;;) {
step(c, t13);
if (!(true)) break;
scratch.n = 0;
put_lit(&scratch, "p\012");
enc_Int(&scratch, &v1);
Str t14 = str_of_buf(c, scratch.p, scratch.n);
R1 t15 = {.f_x = v1, .f_name = t14};
{ Buf *t16 = yield_begin(c); enc_R1(t16, &t15); yield_end(c); }
v1 = i_add(c, v1, 1LL, 20);
}
step_end(c, t13);
}
typedef struct { char out; int64_t v0; } t17env;
static void t17f(Ctx *c, void *env_, int64_t i_) { t17env *env = env_; (void)i_; (void)env; int64_t v0 = env->v0; (void)v0;

if ((v0 == 0LL)) {
E0 t18; t18.tag = 0; t18.u.v0.a0 = v0;
E0 *t18e = alloc(c, sizeof *t18e); *t18e = t18; c->err = 1; c->errv = t18e; { return; }
}
Region *t19 = c->rg;
for (int64_t t20 = 0LL, t21 = 10LL; t20 < t21; t20++) { int64_t v1 = t20; (void)v1;

step(c, t19);
if ((v1 == v0)) {
E0 t22; t22.tag = 0; t22.u.v0.a0 = v0;
E0 *t22e = alloc(c, sizeof *t22e); *t22e = t22; c->err = 1; c->errv = t22e; { step_keep(c, t19); return; }
}
scratch.n = 0;
put_lit(&scratch, "e");
enc_Int(&scratch, &v1);
Str t23 = str_of_buf(c, scratch.p, scratch.n);
{ Buf *t24 = yield_begin(c); enc_Str(t24, &t23); yield_end(c); }
}
step_end(c, t19);
}
typedef struct { char out; StreamP v0; } t25env;
static void t25f(Ctx *c, void *env_, int64_t i_) { t25env *env = env_; (void)i_; (void)env; StreamP v0 = env->v0; (void)v0;

Region *t26 = c->rg;
Stream *t27 = v0;
for (;;) { step(c, t26); int64_t v1; if (!stream_next(c, t27, (bool (*)(In *, void *))dec_Int, &v1)) break; (void)v1;
int64_t t28 = i_mul(c, v1, 2LL, 34);
{ Buf *t29 = yield_begin(c); enc_Int(t29, &t28); yield_end(c); }
}
stream_close(c, t27);
step_end(c, t26);
}

// count
static StreamP fn0(Ctx *c, int64_t v0) {
(void)v0;
t1env *t1e = alloc(c, sizeof *t1e); *t1e = (t1env){.out = {0}, .v0 = v0}; Stream *t1 = stream_start(c, t1f, t1e); if (UNLIKELY(c->err)) { StreamP x_ = {0}; return x_; }
return t1;
NEVER(StreamP);
}
static StreamP fn1_in(Ctx *c);
static StreamP fn1(Ctx *c) { Clean *was = c->clean; StreamP r = fn1_in(c); clean_to(c, was); return r; }
// forever
static StreamP fn1_in(Ctx *c) {
t9env *t9e = alloc(c, sizeof *t9e); *t9e = (t9env){.out = {0}}; Stream *t9 = stream_start(c, t9f, t9e); if (UNLIKELY(c->err)) { StreamP x_ = {0}; return x_; }
return t9;
NEVER(StreamP);
}
// open
static int64_t fn2(Ctx *c, int64_t v0) {
(void)v0;
return v0;
NEVER(int64_t);
}
// breaks
static StreamP fn3(Ctx *c, int64_t v0) {
(void)v0;
t17env *t17e = alloc(c, sizeof *t17e); *t17e = (t17env){.out = {0}, .v0 = v0}; Stream *t17 = stream_start(c, t17f, t17e); if (UNLIKELY(c->err)) { StreamP x_ = {0}; return x_; }
return t17;
NEVER(StreamP);
}
// twice
static StreamP fn4(Ctx *c, StreamP v0) {
(void)v0;
t25env *t25e = alloc(c, sizeof *t25e); *t25e = (t25env){.out = {0}, .v0 = v0}; Stream *t25 = stream_start(c, t25f, t25e); if (UNLIKELY(c->err)) { StreamP x_ = {0}; return x_; }
return t25;
NEVER(StreamP);
}
// sum
static int64_t fn5(Ctx *c, StreamP v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t30 = c->rg;
Stream *t31 = v0;
for (;;) { step(c, t30); int64_t v2; if (!stream_next(c, t31, (bool (*)(In *, void *))dec_Int, &v2)) break; (void)v2;
v1 = i_add(c, v1, v2, 39);
}
stream_close(c, t31);
step_end(c, t30);
return v1;
NEVER(int64_t);
}
// made
static int64_t fn6(Ctx *c) {
O_Int t32; { int64_t *at = table_get((&table0), S("made")); t32.some = at != NULL; if (at) t32.v = *at; }
int64_t t33 = 0LL;
return (t32.some ? t32.v : t33);
NEVER(int64_t);
}
// closed
static int64_t fn7(Ctx *c) {
O_Int t35; { int64_t *at = table_get((&table0), S("closed")); t35.some = at != NULL; if (at) t35.v = *at; }
int64_t t36 = 0LL;
return (t35.some ? t35.v : t36);
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R2 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R2(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  StreamP r = fn0(c, a.f_n); if (LIKELY(!c->err)) { stream_answer(c, r); tasks_end(c); return; } tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Stream(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  (void)data;
  StreamP r = fn1(c); if (LIKELY(!c->err)) { stream_answer(c, r); tasks_end(c); return; } tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Stream(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  StreamP r = fn3(c, a.f_at); if (LIKELY(!c->err)) { stream_answer(c, r); tasks_end(c); return; } tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Stream(out, &r); }
}
static void run4(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  StreamP r = fn4(c, a.f_xs); if (LIKELY(!c->err)) { stream_answer(c, r); tasks_end(c); return; } tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Stream(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R7 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R7(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn5(c, a.f_xs); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn6(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run7(Ctx *c, Str data, Buf *out) {
  (void)data;
  int64_t r = fn7(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"bad\",\"message\":\"Bad\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"at\":"); enc_Int(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"flow::count", "{\"type\":\"registerfunction\",\"id\":\"flow::count\",\"description\":\"Counts up\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"count input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"integer\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run0, true, false, false, NULL},
  {"flow::forever", "{\"type\":\"registerfunction\",\"id\":\"flow::forever\",\"description\":\"Does not end by itself\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"forever input\",\"x-iii-args\":[]},\"response_format\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"integer\"},\"name\":{\"type\":\"string\"}},\"required\":[\"x\",\"name\"],\"title\":\"Point\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, true, false, false, NULL},
  {"flow::breaks", "{\"type\":\"registerfunction\",\"id\":\"flow::breaks\",\"description\":\"Breaks at a place\",\"request_format\":{\"type\":\"object\",\"properties\":{\"at\":{\"type\":\"integer\"}},\"required\":[\"at\"],\"title\":\"breaks input\",\"x-iii-args\":[\"at\"]},\"response_format\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"string\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"bad\",\"payload\":{\"type\":\"object\",\"properties\":{\"at\":{\"type\":\"integer\"}},\"required\":[\"at\"]}}]}}", run3, true, false, true, NULL},
  {"flow::twice", "{\"type\":\"registerfunction\",\"id\":\"flow::twice\",\"description\":\"Reads one stream and gives another\",\"request_format\":{\"type\":\"object\",\"properties\":{\"xs\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"integer\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}}},\"required\":[\"xs\"],\"title\":\"twice input\",\"x-iii-args\":[\"xs\"]},\"response_format\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"integer\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run4, true, false, true, NULL},
  {"flow::sum", "{\"type\":\"registerfunction\",\"id\":\"flow::sum\",\"description\":\"Adds up what comes\",\"request_format\":{\"type\":\"object\",\"properties\":{\"xs\":{\"title\":\"InputStream\",\"type\":\"object\",\"required\":[\"channel_id\",\"access_key\",\"direction\"],\"x-iii-items\":{\"type\":\"integer\"},\"properties\":{\"channel_id\":{\"type\":\"string\"},\"access_key\":{\"type\":\"string\"},\"direction\":{\"type\":\"string\",\"enum\":[\"read\"]}}}},\"required\":[\"xs\"],\"title\":\"sum input\",\"x-iii-args\":[\"xs\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run5, true, false, true, NULL},
  {"flow::made", "{\"type\":\"registerfunction\",\"id\":\"flow::made\",\"description\":\"How far `count` got\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"made input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, false, false, false, NULL},
  {"flow::closed", "{\"type\":\"registerfunction\",\"id\":\"flow::closed\",\"description\":\"Was it given back\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"closed input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run7, false, false, false, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_flow = {"flow", functions, 7, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_flow};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
