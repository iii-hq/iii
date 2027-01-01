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
struct R1 { Str f_by; Str f_from; Str f_tenant; Str f_text; };
typedef struct R2 R2;
struct R2 { Str f_tenant; };
typedef struct { bool some; R2 v; } O_R2;
typedef struct { bool some; int64_t v; } O_Int;
typedef struct { bool some; Str v; } O_Str;
typedef struct R4 R4;
struct R4 { O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; };
typedef struct { bool some; R4 v; } O_R4;
typedef struct R3 R3;
struct R3 { O_Str f_worker_5f_id; O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; O_R4 f_parent; };
typedef struct { bool some; R3 v; } O_R3;
typedef struct R5 R5;
struct R5 { Str f_text; };
typedef struct R6 R6;
struct R6 { Str f_text; };
static bool dec_R2(In *in, R2 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "tenant", 6)) { if (!dec_Str(in, &v->f_tenant)) return bad(in, "`tenant`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`tenant` is missing"); return true; }
static bool dec_R3(In *in, R3 *v);
static bool dec_O_R4(In *in, O_R4 *v);
static bool dec_R4(In *in, R4 *v);
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R4(In *in, R4 *v) { v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_O_R4(In *in, O_R4 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R4(in, &v->v); }
static bool dec_R3(In *in, R3 *v) { v->f_parent.some = false; v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; v->f_worker_5f_id.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "parent", 6)) { if (!dec_O_R4(in, &v->f_parent)) return bad(in, "`parent`: a value of the type Option<{ worker_name: Option<String>, function_id: Option<String>, invocation_id: Option<String> }> is needed"); seen |= 1ull << 4; continue; } break;
    case 9: if (!memcmp(k.p, "worker_id", 9)) { if (!dec_O_Str(in, &v->f_worker_5f_id)) return bad(in, "`worker_id`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } break;
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "text", 4)) { if (!dec_Str(in, &v->f_text)) return bad(in, "`text`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`text` is missing"); return true; }
static void enc_R1(Buf *b, const R1 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"by\":"); enc_Str(b, &v->f_by); put_lit(b, ",\"from\":"); enc_Str(b, &v->f_from); put_lit(b, ",\"tenant\":"); enc_Str(b, &v->f_tenant); put_lit(b, ",\"text\":"); enc_Str(b, &v->f_text); put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "text", 4)) { if (!dec_Str(in, &v->f_text)) return bad(in, "`text`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`text` is missing"); return true; }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static Table table0; // Seen
static R1 fn0(Ctx *c, Str v0);
static int64_t fn1(Ctx *c, Str v0);

// sign
static R1 fn0(Ctx *c, Str v0) {
(void)v0;
Str t1 = call_metadata(c);
O_R2 t2; memset(&t2, 0, sizeof t2); { In in = {t1.p, t1.p + t1.n, c->rg, NULL, 0}; t2.some = dec_R2(&in, &t2.v); ws(&in); if (in.p != in.e) t2.some = false; }
O_R2 v1 = t2; (void)v1;
Mark t3 = *c->rg;
O_Int t4; { int64_t *at = table_get((&table0), v0); t4.some = at != NULL; if (at) t4.v = *at; }
int64_t t5 = 0LL;
int64_t t7 = i_add(c, (t4.some ? t4.v : t5), 1LL, 5);
{ int64_t v = t7; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table0), v0, at); }
region_reset(c->rg, &t3);
Str t9 = call_caller(c);
O_R3 t10; memset(&t10, 0, sizeof t10); { In in = {t9.p, t9.p + t9.n, c->rg, NULL, 0}; t10.some = dec_R3(&in, &t10.v); ws(&in); if (in.p != in.e) t10.some = false; }
Str t11;
if (t10.some) { R3 v2 = t10.v; (void)v2; 
Str t13 = S("nobody");
t11 = (v2.f_worker_5f_name.some ? v2.f_worker_5f_name.v : t13);
goto L12;
}
if (!t10.some) { 
t11 = S("nobody");
goto L12;
}
__builtin_unreachable();
L12:;
Str t15 = t11;
Str t16 = call_caller(c);
O_R3 t17; memset(&t17, 0, sizeof t17); { In in = {t16.p, t16.p + t16.n, c->rg, NULL, 0}; t17.some = dec_R3(&in, &t17.v); ws(&in); if (in.p != in.e) t17.some = false; }
Str t18;
if (t17.some) { R3 v3 = t17.v; (void)v3; 
Str t20 = S("");
t18 = (v3.f_function_5f_id.some ? v3.f_function_5f_id.v : t20);
goto L19;
}
if (!t17.some) { 
t18 = S("");
goto L19;
}
__builtin_unreachable();
L19:;
Str t22 = t18;
Str t23;
if (v1.some) { R2 v4 = v1.v; (void)v4; 
t23 = v4.f_tenant;
goto L24;
}
if (!v1.some) { 
t23 = S("none");
goto L24;
}
__builtin_unreachable();
L24:;
R1 t25 = {.f_by = t15, .f_from = t22, .f_tenant = t23, .f_text = v0};
return t25;
NEVER(R1);
}
// signed
static int64_t fn1(Ctx *c, Str v0) {
(void)v0;
O_Int t26; { int64_t *at = table_get((&table0), v0); t26.some = at != NULL; if (at) t26.v = *at; }
int64_t t27 = 0LL;
return (t26.some ? t26.v : t27);
NEVER(int64_t);
}

static void run0(Ctx *c, Str data, Buf *out) {
  R5 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R5(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R1 r = fn0(c, a.f_text); if (LIKELY(!c->err)) { out->n = 0; enc_R1(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R6 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  int64_t r = fn1(c, a.f_text); if (LIKELY(!c->err)) { out->n = 0; enc_Int(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"clerk::sign", "{\"type\":\"registerfunction\",\"id\":\"clerk::sign\",\"description\":\"Who calls, and for whom.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"],\"title\":\"sign input\",\"x-iii-args\":[\"text\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"by\":{\"type\":\"string\"},\"from\":{\"type\":\"string\"},\"tenant\":{\"type\":\"string\"},\"text\":{\"type\":\"string\"}},\"required\":[\"by\",\"from\",\"tenant\",\"text\"]},\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"clerk:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"clerk:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run0, false, false, false, NULL},
  {"clerk::signed", "{\"type\":\"registerfunction\",\"id\":\"clerk::signed\",\"description\":\"How often this was signed.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"],\"title\":\"signed input\",\"x-iii-args\":[\"text\"]},\"response_format\":{\"type\":\"integer\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"clerk:Seen\",\"place\":{\"memory\":\"Seen\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, false, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_clerk = {"clerk", functions, 2, observers, 0, write_error, NULL, NULL, true, NULL, NULL};
const Part *const parts[] = {&part_clerk};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
