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
struct R3 { int64_t f_x; Str f_name; };
typedef struct R5 R5;
struct R5 { StreamP f_xs; };
typedef struct R7 R7;
struct R7 { StreamP f_xs; };
typedef struct R9 R9;
struct R9 { int64_t f_n; };
typedef struct R11 R11;
struct R11 { int64_t f_at; };
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v0; } u; };
typedef struct R4 R4;
struct R4 { int64_t f_n; };
typedef struct R6 R6;
struct R6 { int64_t f_n; };
typedef struct R8 R8;
struct R8 { int64_t f_n; };
typedef struct R10 R10;
struct R10 { int64_t f_n; };
typedef struct R13 R13;
struct R13 { int64_t f_at; };
typedef struct R14 R14;
struct R14 { int64_t f_n; };
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static bool dec_Stream(In *in, StreamP *v);
static bool dec_Stream(In *in, StreamP *v) { return get_stream(in, v); }
static bool dec_R3(In *in, R3 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "x", 1)) { if (!dec_Int(in, &v->f_x)) return bad(in, "`x`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`x` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`name` is missing"); return true; }
static void enc_R5(Buf *b, const R5 *v);
static void enc_Stream(Buf *b, const StreamP *v);
static void enc_Stream(Buf *b, const StreamP *v) { put_stream(b, *v); }
static void enc_R5(Buf *b, const R5 *v) {  put_lit(b, "{\"xs\":"); enc_Stream(b, &v->f_xs); put_c(b, '}'); }
static void enc_R7(Buf *b, const R7 *v);
static void enc_R7(Buf *b, const R7 *v) {  put_lit(b, "{\"xs\":"); enc_Stream(b, &v->f_xs); put_c(b, '}'); }
static void enc_R9(Buf *b, const R9 *v);
static void enc_R9(Buf *b, const R9 *v) {  put_lit(b, "{\"n\":"); enc_Int(b, &v->f_n); put_c(b, '}'); }
static void enc_R11(Buf *b, const R11 *v);
static void enc_R11(Buf *b, const R11 *v) {  put_lit(b, "{\"at\":"); enc_Int(b, &v->f_at); put_c(b, '}'); }
static COLD bool error_0_0(Ctx *c, Reply r, E0 *v) { In in_ = {r.details.p, r.details.p + r.details.n, c->rg, NULL, 0}, *in = &in_; (void)in;
  if (str_eq(r.code, S("bad"))) { v->tag = 0; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "at", 2)) { if (!dec_Int(in, &v->u.v0.a0)) return bad(in, "`at`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`at` is missing"); return true; }
  return false;
}
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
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
static bool dec_R10(In *in, R10 *v);
static bool dec_R10(In *in, R10 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static bool dec_R13(In *in, R13 *v);
static bool dec_R13(In *in, R13 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "at", 2)) { if (!dec_Int(in, &v->f_at)) return bad(in, "`at`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`at` is missing"); return true; }
static bool dec_R14(In *in, R14 *v);
static bool dec_R14(In *in, R14 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "n", 1)) { if (!dec_Int(in, &v->f_n)) return bad(in, "`n`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`n` is missing"); return true; }
static StreamP fn0(Ctx *c, int64_t v0);
static int64_t fn1(Ctx *c, int64_t v0);
static int64_t fn2(Ctx *c, int64_t v0);
static int64_t fn3(Ctx *c, int64_t v0);
static int64_t fn4(Ctx *c, int64_t v0);
static int64_t fn5(Ctx *c, int64_t v0);
static int64_t fn6(Ctx *c, int64_t v0);
typedef struct { char out; int64_t v0; } t1env;
static void t1f(Ctx *c, void *env_, int64_t i_) { t1env *env = env_; (void)i_; (void)env; int64_t v0 = env->v0; (void)v0;

Region *t2 = c->rg;
for (int64_t t3 = 0LL, t4 = v0; t3 < t4; t3++) { int64_t v1 = t3; (void)v1;

step(c, t2);
if ((i_rem(c, v1, 2LL, 3) == 1LL)) {
{ Buf *t5 = yield_begin(c); enc_Int(t5, &v1); yield_end(c); }
}
}
step_end(c, t2);
}

// odd
static StreamP fn0(Ctx *c, int64_t v0) {
(void)v0;
t1env *t1e = alloc(c, sizeof *t1e); *t1e = (t1env){.out = {0}, .v0 = v0}; Stream *t1 = stream_start(c, t1f, t1e); if (UNLIKELY(c->err)) { StreamP x_ = {0}; return x_; }
return t1;
NEVER(StreamP);
}
// some
static int64_t fn1(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t6 = c->rg;
Pending t7; { size_t t8 = call_begin(c, S("flow::forever"), &t7);
put_lit(&tx, "{}");
call_end(t8); }
Reply t9 = call_wait(c, t7);
if (UNLIKELY(!t9.ok)) {
reply_fail(c, t9); }
StreamP t10; { In in = {t9.value.p, t9.value.p + t9.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Stream(&in, &t10))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Stream *t11 = t10;
for (;;) { step(c, t6); R3 v2; if (!stream_next(c, t11, (bool (*)(In *, void *))dec_R3, &v2)) break; (void)v2;
if ((v2.f_x == v0)) {
break;
}
v1 = i_add(c, v1, v2.f_x, 9);
}
stream_close(c, t11);
step_end(c, t6);
return v1;
NEVER(int64_t);
}
// there
static int64_t fn2(Ctx *c, int64_t v0) {
(void)v0;
StreamP t12 = fn0(c, v0);
R5 t13 = {.f_xs = t12};
stream_share(c, t13.f_xs);
Pending t14; { size_t t15 = call_begin(c, S("flow::sum"), &t14);
enc_R5(&tx, &t13);
call_end(t15); }
Reply t16 = call_wait(c, t14);
if (UNLIKELY(!t16.ok)) {
reply_fail(c, t16); }
int64_t t17; { In in = {t16.value.p, t16.value.p + t16.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Int(&in, &t17))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t17;
NEVER(int64_t);
}
// around
static int64_t fn3(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t18 = c->rg;
StreamP t19 = fn0(c, v0);
R7 t20 = {.f_xs = t19};
stream_share(c, t20.f_xs);
Pending t21; { size_t t22 = call_begin(c, S("flow::twice"), &t21);
enc_R7(&tx, &t20);
call_end(t22); }
Reply t23 = call_wait(c, t21);
if (UNLIKELY(!t23.ok)) {
reply_fail(c, t23); }
StreamP t24; { In in = {t23.value.p, t23.value.p + t23.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Stream(&in, &t24))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Stream *t25 = t24;
for (;;) { step(c, t18); int64_t v2; if (!stream_next(c, t25, (bool (*)(In *, void *))dec_Int, &v2)) break; (void)v2;
v1 = i_add(c, v1, v2, 17);
}
stream_close(c, t25);
step_end(c, t18);
return v1;
NEVER(int64_t);
}
// on
static int64_t fn4(Ctx *c, int64_t v0) {
(void)v0;
R9 t26 = {.f_n = v0};
Pending t27; { size_t t28 = call_begin(c, S("flow::count"), &t27);
enc_R9(&tx, &t26);
call_end(t28); }
Reply t29 = call_wait(c, t27);
if (UNLIKELY(!t29.ok)) {
reply_fail(c, t29); }
StreamP t30; { In in = {t29.value.p, t29.value.p + t29.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Stream(&in, &t30))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R5 t31 = {.f_xs = t30};
stream_share(c, t31.f_xs);
Pending t32; { size_t t33 = call_begin(c, S("flow::sum"), &t32);
enc_R5(&tx, &t31);
call_end(t33); }
Reply t34 = call_wait(c, t32);
if (UNLIKELY(!t34.ok)) {
reply_fail(c, t34); }
int64_t t35; { In in = {t34.value.p, t34.value.p + t34.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Int(&in, &t35))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t35;
NEVER(int64_t);
}
// all
static int64_t fn5(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t36 = c->rg;
R11 t37 = {.f_at = v0};
Pending t38; { size_t t39 = call_begin(c, S("flow::breaks"), &t38);
enc_R11(&tx, &t37);
call_end(t39); }
Reply t40 = call_wait(c, t38);
if (UNLIKELY(!t40.ok)) {
E0 *x = alloc(c, sizeof *x); if (error_0_0(c, t40, x)) { c->err = 1; c->errv = x; { int64_t x_ = {0}; return x_; } }
reply_fail(c, t40); }
StreamP t41; { In in = {t40.value.p, t40.value.p + t40.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Stream(&in, &t41))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Stream *t42 = t41;
for (;;) { step(c, t36); Str v2; if (!stream_text(c, t42, &v2)) break; (void)v2;
v1 = i_add(c, v1, v2.n, 25);
}
stream_close(c, t42);
step_end(c, t36);
return v1;
NEVER(int64_t);
}
// many
static int64_t fn6(Ctx *c, int64_t v0) {
(void)v0;
int64_t v1 = 0LL; (void)v1;
Region *t44 = c->rg;
R9 t45 = {.f_n = v0};
Pending t46; { size_t t47 = call_begin(c, S("flow::count"), &t46);
enc_R9(&tx, &t45);
call_end(t47); }
Reply t48 = call_wait(c, t46);
if (UNLIKELY(!t48.ok)) {
reply_fail(c, t48); }
StreamP t49; { In in = {t48.value.p, t48.value.p + t48.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Stream(&in, &t49))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Stream *t50 = t49;
for (;;) { step(c, t44); int64_t v2; if (!stream_next(c, t50, (bool (*)(In *, void *))dec_Int, &v2)) break; (void)v2;
v1 = i_add(c, v1, v2, 31);
}
stream_close(c, t50);
step_end(c, t44);
return v1;
NEVER(int64_t);
}

static void run1(Ctx *c, Str data, Buf *out) {
  R4 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R4(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn2(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R8 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R8(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn3(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run4(Ctx *c, Str data, Buf *out) {
  R10 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R10(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn4(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R13 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R13(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn5(c, a.f_at); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  R14 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R14(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn6(c, a.f_n); tasks_end(c); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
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
  {"sink::some", "{\"type\":\"registerfunction\",\"id\":\"sink::some\",\"description\":\"Takes some\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"some input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::forever\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"from\":{\"function\":\"flow::forever\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, true, false, true, NULL},
  {"sink::there", "{\"type\":\"registerfunction\",\"id\":\"sink::there\",\"description\":\"Sends a stream there\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"there input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::sum\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, true, false, true, NULL},
  {"sink::around", "{\"type\":\"registerfunction\",\"id\":\"sink::around\",\"description\":\"There and back again\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"around input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::twice\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, true, false, true, NULL},
  {"sink::on", "{\"type\":\"registerfunction\",\"id\":\"sink::on\",\"description\":\"Passes one on\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"on input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::sum\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"flow::count\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"from\":{\"function\":\"flow::count\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run4, true, false, true, NULL},
  {"sink::all", "{\"type\":\"registerfunction\",\"id\":\"sink::all\",\"description\":\"Reads until it breaks\",\"request_format\":{\"type\":\"object\",\"properties\":{\"at\":{\"type\":\"integer\"}},\"required\":[\"at\"],\"title\":\"all input\",\"x-iii-args\":[\"at\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::breaks\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"bad\",\"payload\":{\"type\":\"object\",\"properties\":{\"at\":{\"type\":\"integer\"}},\"required\":[\"at\"]}}]}}", run5, true, false, true, NULL},
  {"sink::many", "{\"type\":\"registerfunction\",\"id\":\"sink::many\",\"description\":\"Reads very many\",\"request_format\":{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"],\"title\":\"many input\",\"x-iii-args\":[\"n\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"flow::count\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"flow:Seen\",\"place\":{\"memory\":\"Seen\"},\"from\":{\"function\":\"flow::count\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, true, false, true, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_sink = {"sink", functions, 6, observers, 0, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_sink};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
