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
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R3 R3;
struct R3 { bool f_ok; int64_t f_sum; };
typedef struct { bool some; Str v; } O_Str;
typedef struct R1 R1;
struct R1 { Str f_id; int64_t f_total; Str f_country; O_Str f_coupon; };
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { int64_t a0; } v1; } u; };
typedef struct R5 R5;
struct R5 { Str f_country; int64_t f_total; };
typedef struct R4 R4;
struct R4 { Str f_country; int64_t f_total; };
typedef struct R6 R6;
struct R6 { R1 f_order; };
typedef struct R12 R12;
struct R12 { O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; };
typedef struct { bool some; R12 v; } O_R12;
typedef struct R11 R11;
struct R11 { O_Str f_worker_5f_id; O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; O_R12 f_parent; };
typedef struct { bool some; R11 v; } O_R11;
typedef struct { bool some; double v; } O_Float;
typedef struct { bool some; Str v; } O_Json;
typedef struct R13 R13;
struct R13 { R6 f_input; O_R11 f_caller; Str f_function_5f_id; Str f_invocation_5f_id; Str f_status; O_Int f_started_5f_at_5f_ms; O_Float f_duration_5f_ms; O_Json f_metadata; };
typedef struct R0 R0;
struct R0 { Str f_code; Str f_message; };
typedef struct R9 R9;
struct R9 { O_Str f_only; O_Int f_least; };
typedef struct R7 R7;
struct R7 { Str f_what; };
static void enc_R5(Buf *b, const R5 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R5(Buf *b, const R5 *v) {  put_lit(b, "{\"country\":"); enc_Str(b, &v->f_country); put_lit(b, ",\"total\":"); enc_Int(b, &v->f_total); put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_R1(In *in, R1 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R1(In *in, R1 *v) { v->f_coupon.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Int(in, &v->f_total)) return bad(in, "`total`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 6: if (!memcmp(k.p, "coupon", 6)) { if (!dec_O_Str(in, &v->f_coupon)) return bad(in, "`coupon`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    case 7: if (!memcmp(k.p, "country", 7)) { if (!dec_Str(in, &v->f_country)) return bad(in, "`country`: a value of the type String is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`total` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`country` is missing"); return true; }
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "order", 5)) { if (!dec_R1(in, &v->f_order)) return bad(in, "`order`: a value of the type Order is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`order` is missing"); return true; }
static void enc_R3(Buf *b, const R3 *v);
static void enc_Bool(Buf *b, const bool *v);
static void enc_Bool(Buf *b, const bool *v) { if (*v) put_lit(b, "true"); else put_lit(b, "false"); }
static void enc_R3(Buf *b, const R3 *v) {  put_lit(b, "{\"ok\":"); enc_Bool(b, &v->f_ok); put_lit(b, ",\"sum\":"); enc_Int(b, &v->f_sum); put_c(b, '}'); }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Int(in, &v->f_total)) return bad(in, "`total`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 7: if (!memcmp(k.p, "country", 7)) { if (!dec_Str(in, &v->f_country)) return bad(in, "`country`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`country` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`total` is missing"); return true; }
static void enc_R4(Buf *b, const R4 *v);
static void enc_R4(Buf *b, const R4 *v) {  put_lit(b, "{\"country\":"); enc_Str(b, &v->f_country); put_lit(b, ",\"total\":"); enc_Int(b, &v->f_total); put_c(b, '}'); }
static bool dec_R9(In *in, R9 *v);
static bool dec_O_Int(In *in, O_Int *v);
static bool dec_O_Int(In *in, O_Int *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Int(in, &v->v); }
static bool dec_R9(In *in, R9 *v) { v->f_least.some = false; v->f_only.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "only", 4)) { if (!dec_O_Str(in, &v->f_only)) return bad(in, "`only`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "least", 5)) { if (!dec_O_Int(in, &v->f_least)) return bad(in, "`least`: a value of the type Option<Int> is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_R7(In *in, R7 *v);
static bool dec_R7(In *in, R7 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "what", 4)) { if (!dec_Str(in, &v->f_what)) return bad(in, "`what`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`what` is missing"); return true; }
static bool dec_R3(In *in, R3 *v);
static bool dec_Bool(In *in, bool *v);
static bool dec_Bool(In *in, bool *v) { return get_bool(in, v); }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "ok", 2)) { if (!dec_Bool(in, &v->f_ok)) return bad(in, "`ok`: a value of the type Bool is needed"); seen |= 1ull << 0; continue; } break;
    case 3: if (!memcmp(k.p, "sum", 3)) { if (!dec_Int(in, &v->f_sum)) return bad(in, "`sum`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`ok` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`sum` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static bool dec_R13(In *in, R13 *v);
static bool dec_O_R11(In *in, O_R11 *v);
static bool dec_R11(In *in, R11 *v);
static bool dec_O_R12(In *in, O_R12 *v);
static bool dec_R12(In *in, R12 *v);
static bool dec_R12(In *in, R12 *v) { v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_O_R12(In *in, O_R12 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R12(in, &v->v); }
static bool dec_R11(In *in, R11 *v) { v->f_parent.some = false; v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; v->f_worker_5f_id.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "parent", 6)) { if (!dec_O_R12(in, &v->f_parent)) return bad(in, "`parent`: a value of the type Option<{ worker_name: Option<String>, function_id: Option<String>, invocation_id: Option<String> }> is needed"); seen |= 1ull << 4; continue; } break;
    case 9: if (!memcmp(k.p, "worker_id", 9)) { if (!dec_O_Str(in, &v->f_worker_5f_id)) return bad(in, "`worker_id`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } break;
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_O_R11(In *in, O_R11 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R11(in, &v->v); }
static bool dec_O_Json(In *in, O_Json *v);
static bool dec_Json(In *in, Str *v);
static bool dec_Json(In *in, Str *v) { return get_skip(in, v); }
static bool dec_O_Json(In *in, O_Json *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Json(in, &v->v); }
static bool dec_O_Float(In *in, O_Float *v);
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_O_Float(In *in, O_Float *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Float(in, &v->v); }
static bool dec_R13(In *in, R13 *v) { v->f_metadata.some = false; v->f_duration_5f_ms.some = false; v->f_started_5f_at_5f_ms.some = false; v->f_caller.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "input", 5)) { if (!dec_R6(in, &v->f_input)) return bad(in, "`input`: a value of the type place input is needed"); seen |= 1ull << 0; continue; } break;
    case 6: if (!memcmp(k.p, "caller", 6)) { if (!dec_O_R11(in, &v->f_caller)) return bad(in, "`caller`: a value of the type Option<Caller> is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "status", 6)) { if (!dec_Str(in, &v->f_status)) return bad(in, "`status`: a value of the type String is needed"); seen |= 1ull << 4; continue; } break;
    case 8: if (!memcmp(k.p, "metadata", 8)) { if (!dec_O_Json(in, &v->f_metadata)) return bad(in, "`metadata`: a value of the type Option<Json> is needed"); seen |= 1ull << 7; continue; } break;
    case 11: if (!memcmp(k.p, "function_id", 11)) { if (!dec_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type String is needed"); seen |= 1ull << 2; continue; } if (!memcmp(k.p, "duration_ms", 11)) { if (!dec_O_Float(in, &v->f_duration_5f_ms)) return bad(in, "`duration_ms`: a value of the type Option<Float> is needed"); seen |= 1ull << 6; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type String is needed"); seen |= 1ull << 3; continue; } if (!memcmp(k.p, "started_at_ms", 13)) { if (!dec_O_Int(in, &v->f_started_5f_at_5f_ms)) return bad(in, "`started_at_ms`: a value of the type Option<Int> is needed"); seen |= 1ull << 5; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`input` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`function_id` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`invocation_id` is missing"); if (!(seen >> 4 & 1)) return bad(in, "`status` is missing"); return true; }
static bool dec_R0(In *in, R0 *v);
static bool dec_R0(In *in, R0 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "code", 4)) { if (!dec_Str(in, &v->f_code)) return bad(in, "`code`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 7: if (!memcmp(k.p, "message", 7)) { if (!dec_Str(in, &v->f_message)) return bad(in, "`message`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`code` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`message` is missing"); return true; }
static bool dec_R4(In *in, R4 *v);
static bool dec_R4(In *in, R4 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Int(in, &v->f_total)) return bad(in, "`total`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 7: if (!memcmp(k.p, "country", 7)) { if (!dec_Str(in, &v->f_country)) return bad(in, "`country`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`country` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`total` is missing"); return true; }
static Table table0; // Log
static char fn0(Ctx *c, Str v0);
static R3 fn1(Ctx *c, const R1 *v0);
static R4 fn2(Ctx *c, Str v0, int64_t v1);
static int64_t fn3(Ctx *c, Str v0);
static bool fn4(Ctx *c, O_Str v0, O_Int v1, Str v2, int64_t v3);
static char fn5(Ctx *c, R3 v0);
static char fn6(Ctx *c, R3 v0, const R13 *v1);
static int64_t fn7(Ctx *c, int64_t v0, int64_t v1);
static char fn8(Ctx *c, const R0 *v0);
static char fn9(Ctx *c, const R0 *v0, const R13 *v1);
static bool fn10(Ctx *c, O_Str v0);
static char fn11(Ctx *c);
static char fn12(Ctx *c, const R4 *v0);
static char fn13(Ctx *c, const R4 *v0);
static char fn14(Ctx *c, const R4 *v0);

// note
static char fn0(Ctx *c, Str v0) {
(void)v0;
Mark t1 = *c->rg;
O_Int t2; { int64_t *at = table_get((&table0), v0); t2.some = at != NULL; if (at) t2.v = *at; }
int64_t t3 = 0LL;
int64_t t5 = i_add(c, (t2.some ? t2.v : t3), 1LL, 4);
{ int64_t v = t5; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), v0, at); }
region_reset(c->rg, &t1);
return 0;
}
// place
static R3 fn1(Ctx *c, const R1 *v0) {
(void)v0;
if (((*v0).f_total == 0LL)) {
E0 t7; t7.tag = 0;
E0 *t7e = alloc(c, sizeof *t7e); *t7e = t7; c->err = 1; c->errv = t7e; { R3 x_ = {0}; return x_; }
}
if (((*v0).f_total > 5000LL)) {
E0 t8; t8.tag = 1; t8.u.v1.a0 = 5000LL;
E0 *t8e = alloc(c, sizeof *t8e); *t8e = t8; c->err = 1; c->errv = t8e; { R3 x_ = {0}; return x_; }
}
R5 t9 = {.f_country = (*v0).f_country, .f_total = (*v0).f_total};
{ static void *who; if (emit_heard(S("watch::changed"), &who)) { size_t at = emit_begin(c, S("watch::changed")); enc_R5(&tx, &t9); emit_end(at); } }
R3 t10 = {.f_ok = true, .f_sum = (*v0).f_total};
return t10;
NEVER(R3);
}
// changed
static R4 fn2(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
R4 t11 = {.f_country = v0, .f_total = v1};
return t11;
NEVER(R4);
}
// noted
static int64_t fn3(Ctx *c, Str v0) {
(void)v0;
O_Int t12; { int64_t *at = table_get((&table0), v0); t12.some = at != NULL; if (at) t12.v = *at; }
int64_t t13 = 0LL;
return (t12.some ? t12.v : t13);
NEVER(int64_t);
}
// (for changed)
static bool fn4(Ctx *c, O_Str v0, O_Int v1, Str v2, int64_t v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
int64_t t15 = 0LL;
int64_t v4 = (v1.some ? v1.v : t15); (void)v4;
return (str_eq((v0.some ? v0.v : v2), v2) && (v3 >= v4));
NEVER(bool);
}
// observer-1
static char fn5(Ctx *c, R3 v0) {
(void)v0;
Mark t18 = *c->rg;
fn0(c, S("big"));
region_reset(c->rg, &t18);
return 0;
}
// observer-2
static char fn6(Ctx *c, R3 v0, const R13 *v1) {
(void)v0;
(void)v1;
int64_t t19 = fn7(c, v0.f_sum, 2LL);
if (!((t19 == 1LL))) {
return 0;
}
Mark t20 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "odd ");
put_raw(&scratch, (*v1).f_input.f_order.f_id.p, (size_t)(*v1).f_input.f_order.f_id.n);
Str t21 = str_of_buf(c, scratch.p, scratch.n);
fn0(c, t21);
region_reset(c->rg, &t20);
return 0;
}
// Int.mod<>
static int64_t fn7(Ctx *c, int64_t v0, int64_t v1) {
(void)v0;
(void)v1;
return i_rem(c, i_add(c, i_rem(c, v0, v1, 0), v1, 0), v1, 0);
NEVER(int64_t);
}
// observer-3
static char fn8(Ctx *c, const R0 *v0) {
(void)v0;
Mark t22 = *c->rg;
fn0(c, (*v0).f_code);
region_reset(c->rg, &t22);
return 0;
}
// observer-4
static char fn9(Ctx *c, const R0 *v0, const R13 *v1) {
(void)v0;
(void)v1;
bool t23 = fn10(c, (*v1).f_input.f_order.f_coupon);
if (!(t23)) {
return 0;
}
Mark t24 = *c->rg;
Str t25 = S("");
Str t27 = ((*v1).f_input.f_order.f_coupon.some ? (*v1).f_input.f_order.f_coupon.v : t25);
scratch.n = 0;
put_lit(&scratch, "coupon ");
put_raw(&scratch, t27.p, (size_t)t27.n);
Str t28 = str_of_buf(c, scratch.p, scratch.n);
fn0(c, t28);
region_reset(c->rg, &t24);
return 0;
}
// Option.is_some<String>
static bool fn10(Ctx *c, O_Str v0) {
(void)v0;
return !((!v0.some));
NEVER(bool);
}
// observer-5
static char fn11(Ctx *c) {
Mark t29 = *c->rg;
fn0(c, S("any"));
region_reset(c->rg, &t29);
return 0;
}
// observer-6
static char fn12(Ctx *c, const R4 *v0) {
(void)v0;
Mark t30 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "US ");
enc_Int(&scratch, &(*v0).f_total);
Str t31 = str_of_buf(c, scratch.p, scratch.n);
fn0(c, t31);
region_reset(c->rg, &t30);
return 0;
}
// observer-7
static char fn13(Ctx *c, const R4 *v0) {
(void)v0;
Mark t32 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "large ");
enc_Int(&scratch, &(*v0).f_total);
Str t33 = str_of_buf(c, scratch.p, scratch.n);
fn0(c, t33);
region_reset(c->rg, &t32);
return 0;
}
// observer-8
static char fn14(Ctx *c, const R4 *v0) {
(void)v0;
Mark t34 = *c->rg;
fn0(c, S("all"));
region_reset(c->rg, &t34);
return 0;
}

static void run1(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R3 r = fn1(c, &a.f_order); if (LIKELY(!c->err)) { out->n = 0; enc_R3(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R4 r = fn2(c, a.f_country, a.f_total); if (LIKELY(!c->err)) { out->n = 0; enc_R4(out, &r); }
}
static bool seek2(Ctx *c, Str args, Str data) {
  R9 a; R5 p; In in = {args.p, args.p + args.n, c->rg, NULL, 0}; if (!args.n) in = (In){"{}", "{}" + 2, c->rg, NULL, 0}; if (!dec_R9(&in, &a)) return false;
  in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; return dec_R5(&in, &p) && fn4(c, a.f_only, a.f_least, p.f_country, p.f_total);
}
static void run3(Ctx *c, Str data, Buf *out) {
  R7 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R7(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn3(c, a.f_what); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R3 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R3(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R3(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn5(c, a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run6(Ctx *c, Str data, Buf *out) {
  R3 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R3(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R3(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  R13 b; in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; if (!dec_R13(&in, &b)) iii_fail(c, S("invalid_input"), S("the observed call does not have the input that its function takes"));
  char r = fn6(c, a, &b); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run8(Ctx *c, Str data, Buf *out) {
  R0 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("error"))) { have = dec_R0(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R0(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn8(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run9(Ctx *c, Str data, Buf *out) {
  R0 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("error"))) { have = dec_R0(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R0(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  R13 b; in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; if (!dec_R13(&in, &b)) iii_fail(c, S("invalid_input"), S("the observed call does not have the input that its function takes"));
  char r = fn9(c, &a, &b); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run11(Ctx *c, Str data, Buf *out) {
  Str a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; have = true; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_Json(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_Json(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn11(c); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run12(Ctx *c, Str data, Buf *out) {
  R4 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R4(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R4(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn12(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run13(Ctx *c, Str data, Buf *out) {
  R4 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R4(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R4(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn13(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run14(Ctx *c, Str data, Buf *out) {
  R4 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R4(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R4(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn14(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 1: { const E0 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"orders.empty\",\"message\":\"Empty\"");  put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"orders.too_much\",\"message\":\"TooMuch\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"most\":"); enc_Int(b, &(*v).u.v1.a0); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"watch::place", "{\"type\":\"registerfunction\",\"id\":\"watch::place\",\"description\":\"Places an order\",\"request_format\":{\"type\":\"object\",\"properties\":{\"order\":{\"type\":\"object\",\"properties\":{\"id\":{\"type\":\"string\"},\"total\":{\"type\":\"integer\"},\"country\":{\"type\":\"string\"},\"coupon\":{\"type\":\"string\"}},\"required\":[\"id\",\"total\",\"country\"],\"title\":\"Order\"}},\"required\":[\"order\"],\"title\":\"place input\",\"x-iii-args\":[\"order\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"ok\":{\"type\":\"boolean\"},\"sum\":{\"type\":\"integer\"}},\"required\":[\"ok\",\"sum\"]},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"watch::changed\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"orders.empty\",\"payload\":{\"type\":\"object\",\"properties\":{},\"required\":[]}},{\"code\":\"orders.too_much\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}}]}}", run1, false, false, true, NULL},
  {"watch::changed", "{\"type\":\"registerfunction\",\"id\":\"watch::changed\",\"description\":\"An order came from a country\",\"request_format\":{\"type\":\"object\",\"properties\":{\"country\":{\"type\":\"string\"},\"total\":{\"type\":\"integer\"}},\"required\":[\"country\",\"total\"],\"title\":\"changed input\",\"x-iii-args\":[\"country\",\"total\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"country\":{\"type\":\"string\"},\"total\":{\"type\":\"integer\"}},\"required\":[\"country\",\"total\"]},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"private\":true,\"args_format\":{\"type\":\"object\",\"properties\":{\"only\":{\"type\":\"string\"},\"least\":{\"type\":\"integer\",\"description\":\"0 when it is left out\"}},\"required\":[],\"title\":\"changed args\"}}", run2, false, true, true, seek2},
  {"watch::noted", "{\"type\":\"registerfunction\",\"id\":\"watch::noted\",\"description\":\"How often something was noted\",\"request_format\":{\"type\":\"object\",\"properties\":{\"what\":{\"type\":\"string\"}},\"required\":[\"what\"],\"title\":\"noted input\",\"x-iii-args\":[\"what\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, false, false, false, NULL},
  {"watch::observer-1", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-1\",\"description\":\"Runs after watch::place\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run5, false, false, false, NULL},
  {"watch::observer-2", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-2\",\"description\":\"Runs after watch::place\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run6, false, false, false, NULL},
  {"watch::observer-3", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-3\",\"description\":\"Runs after watch::place failed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run8, false, false, false, NULL},
  {"watch::observer-4", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-4\",\"description\":\"Runs after watch::place failed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run9, false, false, false, NULL},
  {"watch::observer-5", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-5\",\"description\":\"Runs after watch::place\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run11, false, false, false, NULL},
  {"watch::observer-6", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-6\",\"description\":\"Runs after watch::changed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run12, false, false, false, NULL},
  {"watch::observer-7", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-7\",\"description\":\"Runs after watch::changed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run13, false, false, false, NULL},
  {"watch::observer-8", "{\"type\":\"registerfunction\",\"id\":\"watch::observer-8\",\"description\":\"Runs after watch::changed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"watch:Log\",\"place\":{\"memory\":\"Log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run14, false, false, false, NULL},
};
static const Observer observers[] = {
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::place\",\"capture\":[\"output\"],\"filters\":{\"output.sum\":{\"$gt\":500}}},\"target\":{\"function_id\":\"watch::observer-1\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::place\",\"capture\":[\"output\",\"input\"],\"filters\":{\"input.order.country\":{\"$eq\":\"DE\"}}},\"target\":{\"function_id\":\"watch::observer-2\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::place\",\"capture\":[\"error\"]},\"target\":{\"function_id\":\"watch::observer-3\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::place\",\"capture\":[\"error\",\"input\"],\"filters\":{\"error\":{\"$exists\":true}}},\"target\":{\"function_id\":\"watch::observer-4\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::place\",\"capture\":[]},\"target\":{\"function_id\":\"watch::observer-5\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::changed\",\"capture\":[\"output\"],\"args\":{\"only\":\"US\"}},\"target\":{\"function_id\":\"watch::observer-6\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::changed\",\"capture\":[\"output\"],\"args\":{\"least\":1000}},\"target\":{\"function_id\":\"watch::observer-7\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"watch::changed\",\"capture\":[\"output\"]},\"target\":{\"function_id\":\"watch::observer-8\"}}"},
};
const Part part_watch = {"watch", functions, 11, observers, 8, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_watch};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
