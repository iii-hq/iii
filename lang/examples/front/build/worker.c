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
typedef struct { bool some; Str v; } O_Str;
typedef struct R1 R1;
struct R1 { int64_t f_most; Str f_greeting; O_Str f_note; };
typedef struct { bool some; R1 v; } O_R1;
typedef struct R9 R9;
struct R9 { Str f_id; };
typedef struct { bool some; Str v; } O_Json;
typedef struct R12 R12;
struct R12 { Str f_id; Str f_name; Str f_description; Str f_schema; R1 f_initial_5f_value; };
typedef struct R14 R14;
struct R14 { O_Json f_config; Str f_queue; };
typedef struct R15 R15;
struct R15 { bool f_changed; Str f_queue; };
typedef struct R17 R17;
struct R17 { int64_t f_most; };
typedef struct R22 R22;
struct R22 { Str f_error; };
typedef struct R23 R23;
struct R23 { int64_t f_status_5f_code; R22 f_body; };
typedef struct R5 R5;
struct R5 { Str f_id; Str f_sku; int64_t f_count; Str f_state; };
typedef struct { bool some; R5 v; } O_R5;
typedef struct R25 R25;
struct R25 { Str f_key; Str f_scope; };
typedef struct R6 R6;
struct R6 { O_Str f_worker; O_Str f_function; O_Str f_parent; O_Str f_tenant; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R28 R28;
struct R28 { O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; };
typedef struct { bool some; R28 v; } O_R28;
typedef struct R27 R27;
struct R27 { O_Str f_worker_5f_id; O_Str f_worker_5f_name; O_Str f_function_5f_id; O_Str f_invocation_5f_id; O_R28 f_parent; };
typedef struct { bool some; R27 v; } O_R27;
typedef struct R29 R29;
struct R29 { Str f_tenant; };
typedef struct { bool some; R29 v; } O_R29;
typedef struct { Str *p; int64_t n, cap; } L_Json;
typedef struct R30 R30;
struct R30 { Str f_x; Str f_from; Str f_ok; Str f_list; };
typedef struct R31 R31;
struct R31 { O_Int f_x; };
typedef struct R34 R34;
struct R34 { Str f_messageReceiptId; };
typedef struct M_Str_Json M_Str_Json;
MAP(M_Str_Json, Str, Str, hash_str, KEY_STR, FREE_STR)
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { bool a0; } v1; struct { int64_t a0; } v2; struct { double a0; } v3; struct { Str a0; } v4; struct { L_Json a0; } v5; struct { M_Str_Json a0; } v6; } u; };
typedef struct R2 R2;
struct R2 { Str f_id; };
typedef struct M_Str_Str M_Str_Str;
MAP(M_Str_Str, Str, Str, hash_str, KEY_STR, FREE_STR)
typedef struct R3 R3;
struct R3 { Str f_method; M_Str_Str f_path_5f_params; M_Str_Str f_query_5f_params; Str f_body; };
typedef struct R4 R4;
struct R4 { Str f_sku; int64_t f_count; O_Str f_note; };
typedef struct { bool some; R4 v; } O_R4;
typedef struct R42 R42;
struct R42 { Str f_key; Str f_scope; Str f_value; };
typedef struct R43 R43;
struct R43 { Str f_new_5f_value; O_Json f_old_5f_value; };
typedef struct R44 R44;
struct R44 { Str f_data; Str f_topic; };
typedef struct R45 R45;
struct R45 { int64_t f_status_5f_code; R5 f_body; };
typedef struct R47 R47;
struct R47 { R5 f_body; };
typedef struct R51 R51;
struct R51 { Str f_event_5f_type; Str f_key; Str f_new_5f_value; O_Json f_old_5f_value; O_Int f_order; Str f_scope; Str f_type; O_Json f_writer; };
typedef struct R54 R54;
struct R54 { Str f_actual_5f_time; Str f_expression; Str f_scheduled_5f_time; };
typedef struct R21 R21;
struct R21 { int64_t f_ms; };
static void enc_R9(Buf *b, const R9 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R9(Buf *b, const R9 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_c(b, '}'); }
static bool dec_Json(In *in, Str *v);
static bool dec_Json(In *in, Str *v) { return get_skip(in, v); }
static void enc_R1(Buf *b, const R1 *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R1(Buf *b, const R1 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"most\":"); enc_Int(b, &v->f_most); if (more) put_c(b, ','); more = true; put_lit(b, "\"greeting\":"); enc_Str(b, &v->f_greeting); if (v->f_note.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"note\":"); enc_Str(b, &v->f_note.v); } put_c(b, '}'); }
Str json_over(Ctx *c, Str, Str, int l);
static bool dec_R1(In *in, R1 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R1(In *in, R1 *v) { v->f_note.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "most", 4)) { if (!dec_Int(in, &v->f_most)) return bad(in, "`most`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "note", 4)) { if (!dec_O_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    case 8: if (!memcmp(k.p, "greeting", 8)) { if (!dec_Str(in, &v->f_greeting)) return bad(in, "`greeting`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`most` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`greeting` is missing"); return true; }
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_O_Str(const O_Str *v); static void move_O_Str(O_Str *v, char **at);
static size_t size_O_Str(const O_Str *v) { size_t s = 0; (void)v; if (v->some) s += size_Str(&v->v); return s; }
static void move_O_Str(O_Str *v, char **at) { (void)v; (void)at; if (v->some) move_Str(&v->v, at); }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_greeting); s += size_O_Str(&v->f_note); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_greeting, at); move_O_Str(&v->f_note, at); }
static void enc_R12(Buf *b, const R12 *v);
static void enc_Json(Buf *b, const Str *v);
static void enc_Json(Buf *b, const Str *v) { put_raw(b, v->p, (size_t)v->n); }
static void enc_R12(Buf *b, const R12 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_lit(b, ",\"name\":"); enc_Str(b, &v->f_name); put_lit(b, ",\"description\":"); enc_Str(b, &v->f_description); put_lit(b, ",\"schema\":"); enc_Json(b, &v->f_schema); put_lit(b, ",\"initial_value\":"); enc_R1(b, &v->f_initial_5f_value); put_c(b, '}'); }
static void enc_R14(Buf *b, const R14 *v);
static void enc_R14(Buf *b, const R14 *v) { bool more = false; put_c(b, '{'); if (v->f_config.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"config\":"); enc_Json(b, &v->f_config.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"queue\":"); enc_Str(b, &v->f_queue); put_c(b, '}'); }
static bool dec_R15(In *in, R15 *v);
static bool dec_Bool(In *in, bool *v);
static bool dec_Bool(In *in, bool *v) { return get_bool(in, v); }
static bool dec_R15(In *in, R15 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "queue", 5)) { if (!dec_Str(in, &v->f_queue)) return bad(in, "`queue`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 7: if (!memcmp(k.p, "changed", 7)) { if (!dec_Bool(in, &v->f_changed)) return bad(in, "`changed`: a value of the type Bool is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`changed` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`queue` is missing"); return true; }
static void enc_R17(Buf *b, const R17 *v);
static void enc_R17(Buf *b, const R17 *v) {  put_lit(b, "{\"most\":"); enc_Int(b, &v->f_most); put_c(b, '}'); }
static void enc_R23(Buf *b, const R23 *v);
static void enc_R22(Buf *b, const R22 *v);
static void enc_R22(Buf *b, const R22 *v) {  put_lit(b, "{\"error\":"); enc_Str(b, &v->f_error); put_c(b, '}'); }
static void enc_R23(Buf *b, const R23 *v) {  put_lit(b, "{\"status_code\":"); enc_Int(b, &v->f_status_5f_code); put_lit(b, ",\"body\":"); enc_R22(b, &v->f_body); put_c(b, '}'); }
static void enc_R25(Buf *b, const R25 *v);
static void enc_R25(Buf *b, const R25 *v) {  put_lit(b, "{\"key\":"); enc_Str(b, &v->f_key); put_lit(b, ",\"scope\":"); enc_Str(b, &v->f_scope); put_c(b, '}'); }
static bool dec_R5(In *in, R5 *v);
static bool dec_R5(In *in, R5 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 2; continue; } if (!memcmp(k.p, "state", 5)) { if (!dec_Str(in, &v->f_state)) return bad(in, "`state`: a value of the type String is needed"); seen |= 1ull << 3; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`state` is missing"); return true; }
static bool dec_R27(In *in, R27 *v);
static bool dec_O_R28(In *in, O_R28 *v);
static bool dec_R28(In *in, R28 *v);
static bool dec_R28(In *in, R28 *v) { v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_O_R28(In *in, O_R28 *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_R28(in, &v->v); }
static bool dec_R27(In *in, R27 *v) { v->f_parent.some = false; v->f_invocation_5f_id.some = false; v->f_function_5f_id.some = false; v->f_worker_5f_name.some = false; v->f_worker_5f_id.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "parent", 6)) { if (!dec_O_R28(in, &v->f_parent)) return bad(in, "`parent`: a value of the type Option<{ worker_name: Option<String>, function_id: Option<String>, invocation_id: Option<String> }> is needed"); seen |= 1ull << 4; continue; } break;
    case 9: if (!memcmp(k.p, "worker_id", 9)) { if (!dec_O_Str(in, &v->f_worker_5f_id)) return bad(in, "`worker_id`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } break;
    case 11: if (!memcmp(k.p, "worker_name", 11)) { if (!dec_O_Str(in, &v->f_worker_5f_name)) return bad(in, "`worker_name`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "function_id", 11)) { if (!dec_O_Str(in, &v->f_function_5f_id)) return bad(in, "`function_id`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    case 13: if (!memcmp(k.p, "invocation_id", 13)) { if (!dec_O_Str(in, &v->f_invocation_5f_id)) return bad(in, "`invocation_id`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_R29(In *in, R29 *v);
static bool dec_R29(In *in, R29 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "tenant", 6)) { if (!dec_Str(in, &v->f_tenant)) return bad(in, "`tenant`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`tenant` is missing"); return true; }
static void enc_O_R27(Buf *b, const O_R27 *v);
static void enc_R27(Buf *b, const R27 *v);
static void enc_R28(Buf *b, const R28 *v);
static void enc_R28(Buf *b, const R28 *v) { bool more = false; put_c(b, '{'); if (v->f_worker_5f_name.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"worker_name\":"); enc_Str(b, &v->f_worker_5f_name.v); } if (v->f_function_5f_id.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"function_id\":"); enc_Str(b, &v->f_function_5f_id.v); } if (v->f_invocation_5f_id.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"invocation_id\":"); enc_Str(b, &v->f_invocation_5f_id.v); } put_c(b, '}'); }
static void enc_R27(Buf *b, const R27 *v) { bool more = false; put_c(b, '{'); if (v->f_worker_5f_id.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"worker_id\":"); enc_Str(b, &v->f_worker_5f_id.v); } if (v->f_worker_5f_name.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"worker_name\":"); enc_Str(b, &v->f_worker_5f_name.v); } if (v->f_function_5f_id.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"function_id\":"); enc_Str(b, &v->f_function_5f_id.v); } if (v->f_invocation_5f_id.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"invocation_id\":"); enc_Str(b, &v->f_invocation_5f_id.v); } if (v->f_parent.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"parent\":"); enc_R28(b, &v->f_parent.v); } put_c(b, '}'); }
static void enc_O_R27(Buf *b, const O_R27 *v) { if (v->some) enc_R27(b, &v->v); else put_lit(b, "null"); }
static void enc_Bool(Buf *b, const bool *v);
static void enc_Bool(Buf *b, const bool *v) { if (*v) put_lit(b, "true"); else put_lit(b, "false"); }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static inline L_Json new_L_Json(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Json){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Json(Ctx *c, L_Json *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Json m = new_L_Json(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_L_Json(Buf *b, const L_Json *v);
static void enc_L_Json(Buf *b, const L_Json *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Json(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R30(Buf *b, const R30 *v);
static void enc_R30(Buf *b, const R30 *v) {  put_lit(b, "{\"x\":"); enc_Json(b, &v->f_x); put_lit(b, ",\"from\":"); enc_Json(b, &v->f_from); put_lit(b, ",\"ok\":"); enc_Json(b, &v->f_ok); put_lit(b, ",\"list\":"); enc_Json(b, &v->f_list); put_c(b, '}'); }
static void enc_R31(Buf *b, const R31 *v);
static void enc_R31(Buf *b, const R31 *v) { bool more = false; put_c(b, '{'); if (v->f_x.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"x\":"); enc_Int(b, &v->f_x.v); } put_c(b, '}'); }
static bool dec_R6(In *in, R6 *v);
static bool dec_R6(In *in, R6 *v) { v->f_tenant.some = false; v->f_parent.some = false; v->f_function.some = false; v->f_worker.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 6: if (!memcmp(k.p, "worker", 6)) { if (!dec_O_Str(in, &v->f_worker)) return bad(in, "`worker`: a value of the type Option<String> is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "parent", 6)) { if (!dec_O_Str(in, &v->f_parent)) return bad(in, "`parent`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } if (!memcmp(k.p, "tenant", 6)) { if (!dec_O_Str(in, &v->f_tenant)) return bad(in, "`tenant`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    case 8: if (!memcmp(k.p, "function", 8)) { if (!dec_O_Str(in, &v->f_function)) return bad(in, "`function`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static bool dec_R34(In *in, R34 *v);
static bool dec_R34(In *in, R34 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 16: if (!memcmp(k.p, "messageReceiptId", 16)) { if (!dec_Str(in, &v->f_messageReceiptId)) return bad(in, "`messageReceiptId`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`messageReceiptId` is missing"); return true; }
static bool dec_L_Json(In *in, L_Json *v);
static bool dec_L_Json(In *in, L_Json *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Json(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Json(in, &x)) return false; push_L_Json(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_M_Str_Json(In *in, M_Str_Json *v);
static bool dec_M_Str_Json(In *in, M_Str_Json *v) { memset(v, 0, sizeof *v); if (!take(in, '{')) return bad(in, "an object is needed"); if (take(in, '}')) return true; do { Str t; Str k; Str x; if (!get_str(in, &t) || !take(in, ':')) return bad(in, "a key is needed"); k = t; if (!dec_Json(in, &x)) return false; M_Str_Json_set(in->rg, v, k, x); } while (take(in, ',')); return take(in, '}') || bad(in, "an object does not end"); }
static E0 json_kind(Ctx *c, Str s, bool deep) {
  E0 v; memset(&v, 0, sizeof v); In in_ = {s.p, s.p + s.n, c->rg, NULL, 0}, *in = &in_; ws(in); char h = in->p < in->e ? *in->p : 'n';
  switch (h) {
  case 'n': return v; case 't': case 'f': v.tag = 1; v.u.v1.a0 = h == 't'; return v;
  case '"': v.tag = 4; if (deep) get_str(in, &v.u.v4.a0); return v;
  case '[': v.tag = 5; if (deep && !dec_L_Json(in, &v.u.v5.a0)) break; return v;
  case '{': v.tag = 6; if (deep && !dec_M_Str_Json(in, &v.u.v6.a0)) break; return v;
  default: for (const char *p = in->p; p < in->e; p++) if (*p == '.' || *p == 'e' || *p == 'E') goto f;
    v.tag = 2; if (get_int(in, &v.u.v2.a0)) return v;
    in->p = s.p; in->why = NULL;
    f: v.tag = 3; if (get_float(in, &v.u.v3.a0)) return v;
  }
  iii_fail(c, S("trap"), S("this JSON can not be read")); return v;
}
static bool dec_R4(In *in, R4 *v);
static bool dec_N0(In *in, int64_t *v);
static bool fn0(Ctx *c, int64_t v0);
static bool dec_N0(In *in, int64_t *v) { if (!dec_Int(in, v)) return false; Ctx c = {.rg = in->rg}; return LIKELY(fn0(&c, *v)) || bad(in, "this is no Count: `it > 0` is not true"); }
static bool dec_R4(In *in, R4 *v) { v->f_note.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "note", 4)) { if (!dec_O_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_N0(in, &v->f_count)) return bad(in, "`count`: a value of the type Count is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); return true; }
static void enc_R5(Buf *b, const R5 *v);
static void enc_R5(Buf *b, const R5 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_lit(b, ",\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"count\":"); enc_Int(b, &v->f_count); put_lit(b, ",\"state\":"); enc_Str(b, &v->f_state); put_c(b, '}'); }
static void enc_R42(Buf *b, const R42 *v);
static void enc_R42(Buf *b, const R42 *v) {  put_lit(b, "{\"key\":"); enc_Str(b, &v->f_key); put_lit(b, ",\"scope\":"); enc_Str(b, &v->f_scope); put_lit(b, ",\"value\":"); enc_Json(b, &v->f_value); put_c(b, '}'); }
static bool dec_R43(In *in, R43 *v);
static bool dec_O_Json(In *in, O_Json *v);
static bool dec_O_Json(In *in, O_Json *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Json(in, &v->v); }
static bool dec_R43(In *in, R43 *v) { v->f_old_5f_value.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 9: if (!memcmp(k.p, "new_value", 9)) { if (!dec_Json(in, &v->f_new_5f_value)) return bad(in, "`new_value`: a value of the type Json is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "old_value", 9)) { if (!dec_O_Json(in, &v->f_old_5f_value)) return bad(in, "`old_value`: a value of the type Option<Json> is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`new_value` is missing"); return true; }
static void enc_R44(Buf *b, const R44 *v);
static void enc_R44(Buf *b, const R44 *v) {  put_lit(b, "{\"data\":"); enc_Json(b, &v->f_data); put_lit(b, ",\"topic\":"); enc_Str(b, &v->f_topic); put_c(b, '}'); }
static void enc_R45(Buf *b, const R45 *v);
static void enc_R45(Buf *b, const R45 *v) {  put_lit(b, "{\"status_code\":"); enc_Int(b, &v->f_status_5f_code); put_lit(b, ",\"body\":"); enc_R5(b, &v->f_body); put_c(b, '}'); }
static void enc_R47(Buf *b, const R47 *v);
static void enc_R47(Buf *b, const R47 *v) {  put_lit(b, "{\"body\":"); enc_R5(b, &v->f_body); put_c(b, '}'); }
static bool dec_R21(In *in, R21 *v);
static bool dec_R21(In *in, R21 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "ms", 2)) { if (!dec_Int(in, &v->f_ms)) return bad(in, "`ms`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`ms` is missing"); return true; }
static bool dec_R31(In *in, R31 *v);
static bool dec_O_Int(In *in, O_Int *v);
static bool dec_O_Int(In *in, O_Int *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Int(in, &v->v); }
static bool dec_R31(In *in, R31 *v) { v->f_x.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 1: if (!memcmp(k.p, "x", 1)) { if (!dec_O_Int(in, &v->f_x)) return bad(in, "`x`: a value of the type Option<Int> is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  (void)seen; (void)v; return true; }
static void enc_R6(Buf *b, const R6 *v);
static void enc_R6(Buf *b, const R6 *v) { bool more = false; put_c(b, '{'); if (v->f_worker.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"worker\":"); enc_Str(b, &v->f_worker.v); } if (v->f_function.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"function\":"); enc_Str(b, &v->f_function.v); } if (v->f_parent.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"parent\":"); enc_Str(b, &v->f_parent.v); } if (v->f_tenant.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"tenant\":"); enc_Str(b, &v->f_tenant.v); } put_c(b, '}'); }
static bool dec_R2(In *in, R2 *v);
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static bool dec_R3(In *in, R3 *v);
static bool dec_M_Str_Str(In *in, M_Str_Str *v);
static bool dec_M_Str_Str(In *in, M_Str_Str *v) { memset(v, 0, sizeof *v); if (!take(in, '{')) return bad(in, "an object is needed"); if (take(in, '}')) return true; do { Str t; Str k; Str x; if (!get_str(in, &t) || !take(in, ':')) return bad(in, "a key is needed"); k = t; if (!dec_Str(in, &x)) return false; M_Str_Str_set(in->rg, v, k, x); } while (take(in, ',')); return take(in, '}') || bad(in, "an object does not end"); }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "body", 4)) { if (!dec_Json(in, &v->f_body)) return bad(in, "`body`: a value of the type Json is needed"); seen |= 1ull << 3; continue; } break;
    case 6: if (!memcmp(k.p, "method", 6)) { if (!dec_Str(in, &v->f_method)) return bad(in, "`method`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 11: if (!memcmp(k.p, "path_params", 11)) { if (!dec_M_Str_Str(in, &v->f_path_5f_params)) return bad(in, "`path_params`: a value of the type Map<String, String> is needed"); seen |= 1ull << 1; continue; } break;
    case 12: if (!memcmp(k.p, "query_params", 12)) { if (!dec_M_Str_Str(in, &v->f_query_5f_params)) return bad(in, "`query_params`: a value of the type Map<String, String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`method` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`path_params` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`query_params` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`body` is missing"); return true; }
static bool dec_R51(In *in, R51 *v);
static bool dec_R51(In *in, R51 *v) { v->f_writer.some = false; v->f_order.some = false; v->f_old_5f_value.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 4: if (!memcmp(k.p, "type", 4)) { if (!dec_Str(in, &v->f_type)) return bad(in, "`type`: a value of the type String is needed"); seen |= 1ull << 6; continue; } break;
    case 5: if (!memcmp(k.p, "order", 5)) { if (!dec_O_Int(in, &v->f_order)) return bad(in, "`order`: a value of the type Option<Int> is needed"); seen |= 1ull << 4; continue; } if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 5; continue; } break;
    case 6: if (!memcmp(k.p, "writer", 6)) { if (!dec_O_Json(in, &v->f_writer)) return bad(in, "`writer`: a value of the type Option<Json> is needed"); seen |= 1ull << 7; continue; } break;
    case 9: if (!memcmp(k.p, "new_value", 9)) { if (!dec_Json(in, &v->f_new_5f_value)) return bad(in, "`new_value`: a value of the type Json is needed"); seen |= 1ull << 2; continue; } if (!memcmp(k.p, "old_value", 9)) { if (!dec_O_Json(in, &v->f_old_5f_value)) return bad(in, "`old_value`: a value of the type Option<Json> is needed"); seen |= 1ull << 3; continue; } break;
    case 10: if (!memcmp(k.p, "event_type", 10)) { if (!dec_Json(in, &v->f_event_5f_type)) return bad(in, "`event_type`: a value of the type Json is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`event_type` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`new_value` is missing"); if (!(seen >> 5 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 6 & 1)) return bad(in, "`type` is missing"); return true; }
static bool dec_R54(In *in, R54 *v);
static bool dec_R54(In *in, R54 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 10: if (!memcmp(k.p, "expression", 10)) { if (!dec_Str(in, &v->f_expression)) return bad(in, "`expression`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 11: if (!memcmp(k.p, "actual_time", 11)) { if (!dec_Str(in, &v->f_actual_5f_time)) return bad(in, "`actual_time`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 14: if (!memcmp(k.p, "scheduled_time", 14)) { if (!dec_Str(in, &v->f_scheduled_5f_time)) return bad(in, "`scheduled_time`: a value of the type String is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`actual_time` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`expression` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`scheduled_time` is missing"); return true; }
static Table table0; // Iii_config
static bool fn0(Ctx *c, int64_t v0);
static R1 fn1(Ctx *c);
static char fn2(Ctx *c);
static char fn3(Ctx *c);
static char fn4(Ctx *c);
static char fn5(Ctx *c);
static R1 fn6(Ctx *c);
static Str fn7(Ctx *c, int64_t v0);
static Str fn8(Ctx *c, int64_t v0, Str v1);
static O_R5 fn9(Ctx *c, Str v0);
static R6 fn10(Ctx *c, O_Int v0);
static R6 fn11(Ctx *c);
static R6 fn12(Ctx *c);
static Str fn13(Ctx *c);
static R6 fn14(Ctx *c);
static O_Json fn15(Ctx *c, Str v0, Str v1);
static char fn16(Ctx *c, R2 v0);
static Str fn17(Ctx *c, const R3 *v0);
static bool fn18(Ctx *c, O_R4 v0);
static Str fn19(Ctx *c, const R3 *v0);
static char fn20(Ctx *c, const R5 *v0);
static char fn21(Ctx *c, const R51 *v0);
static char fn22(Ctx *c, const R54 *v0);

// (rule Count)
static bool fn0(Ctx *c, int64_t v0) {
(void)v0;
return (v0 > 0LL);
NEVER(bool);
}
// iii_config
static R1 fn1(Ctx *c) {
O_R1 t1; { R1 *at = table_get((&table0), S("")); t1.some = at != NULL; if (at) t1.v = *at; }
O_Str t2 = (O_Str){0};
R1 t3 = {.f_most = 100LL, .f_greeting = S("hello"), .f_note = t2};
return (t1.some ? t1.v : t3);
NEVER(R1);
}
// iii_config_read
static char fn2(Ctx *c) {
Str t5 = ({ Str w = S("front"); env_or("III_CONFIG_NAME", (const char *)w.p); });
R9 t6 = {.f_id = t5};
Pending t7; { size_t t8 = call_begin(c, S("configuration::get"), &t7);
enc_R9(&tx, &t6);
call_end(t8); }
Reply t9 = call_wait(c, t7);
if (UNLIKELY(!t9.ok)) {
reply_fail(c, t9); }
Str t10; { In in = {t9.value.p, t9.value.p + t9.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t10))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Str v0 = t10; (void)v0;
O_Str t11 = (O_Str){0};
R1 t12 = {.f_most = 100LL, .f_greeting = S("hello"), .f_note = t11};
scratch.n = 0; enc_R1(&scratch, &t12); Str t13 = str_of_buf(c, scratch.p, scratch.n);
Str v1 = t13; (void)v1;
Str t14 = S("json_over");
O_Json t15 = fn15(c, v0, S("value"));
Str t16 = S("null");
Str t18 = (t15.some ? t15.v : t16);
Str t20 = json_over(c, t18, v1, 2);
O_R1 t21; memset(&t21, 0, sizeof t21); { In in = {t20.p, t20.p + t20.n, c->rg, NULL, 0}; t21.some = dec_R1(&in, &t21.v); ws(&in); if (in.p != in.e) t21.some = false; }
O_R1 v2 = t21; (void)v2;
Mark t22 = *c->rg;
if (v2.some) { R1 v3 = v2.v; (void)v3; 
Mark t25 = *c->rg;
{ R1 v = v3; R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), S(""), at); }
region_reset(c->rg, &t25);
goto L24;
}
if (!v2.some) { 
Str t27 = S("the configuration does not fit what this worker reads, so the last one stays");
log_say(17, t27, (Str){0});
goto L24;
}
__builtin_unreachable();
L24:;
region_reset(c->rg, &t22);
return 0;
}
// iii_config_start
static char fn3(Ctx *c) {
Str t28 = ({ Str w = S("front"); env_or("III_CONFIG_NAME", (const char *)w.p); });
Str t29 = S("{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\",\"description\":\"Orders larger than this are refused.\"},\"greeting\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"}},\"title\":\"Config\"}");
O_Str t30 = (O_Str){0};
R1 t31 = {.f_most = 100LL, .f_greeting = S("hello"), .f_note = t30};
R12 t32 = {.f_id = t28, .f_name = S("front"), .f_description = S("How this shop front works."), .f_schema = t29, .f_initial_5f_value = t31};
Pending t33; { size_t t34 = call_begin(c, S("configuration::ensure"), &t33);
enc_R12(&tx, &t32);
call_end(t34); }
Reply t35 = call_wait(c, t33);
if (UNLIKELY(!t35.ok)) {
reply_fail(c, t35); }
Str t36; { In in = {t35.value.p, t35.value.p + t35.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t36))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t36);
fn2(c);
return 0;
}
// start
static char fn4(Ctx *c) {
Str t37 = S("{\"concurrency\":2}");
O_Json t38 = {true, t37};
R14 t39 = {.f_queue = S("mail"), .f_config = t38};
Pending t40; { size_t t41 = call_begin(c, S("queue::define"), &t40);
enc_R14(&tx, &t39);
call_end(t41); }
Reply t42 = call_wait(c, t40);
if (UNLIKELY(!t42.ok)) {
reply_fail(c, t42); }
R15 t43; { In in = {t42.value.p, t42.value.p + t42.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R15(&in, &t43))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t43);
Mark t44 = *c->rg;
Str t45 = S("ready");
R1 t46 = fn1(c);
R17 t47 = {.f_most = t46.f_most};
scratch.n = 0; enc_R17(&scratch, &t47); Str t48 = str_of_buf(c, scratch.p, scratch.n);
log_say(9, t45, t48);
region_reset(c->rg, &t44);
return 0;
}
// stop
static char fn5(Ctx *c) {
Str t49 = S("stopped");
log_say(9, t49, (Str){0});
return 0;
}
// settings
static R1 fn6(Ctx *c) {
R1 t50 = fn1(c);
return t50;
NEVER(R1);
}
// slow
static Str fn7(Ctx *c, int64_t v0) {
(void)v0;
nap(c, v0);
return S("done");
NEVER(Str);
}
// bad
static Str fn8(Ctx *c, int64_t v0, Str v1) {
(void)v0;
(void)v1;
R22 t52 = {.f_error = v1};
R23 t53 = {.f_status_5f_code = v0, .f_body = t52};
scratch.n = 0; enc_R23(&scratch, &t53); Str t54 = str_of_buf(c, scratch.p, scratch.n);
return t54;
NEVER(Str);
}
// saved
static O_R5 fn9(Ctx *c, Str v0) {
(void)v0;
R25 t55 = {.f_key = v0, .f_scope = S("orders")};
Pending t56; { size_t t57 = call_begin(c, S("state::get"), &t56);
enc_R25(&tx, &t55);
call_end(t57); }
Reply t58 = call_wait(c, t56);
if (UNLIKELY(!t58.ok)) {
reply_fail(c, t58); }
Str t59; { In in = {t58.value.p, t58.value.p + t58.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t59))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
O_R5 t60; memset(&t60, 0, sizeof t60); { In in = {t59.p, t59.p + t59.n, c->rg, NULL, 0}; t60.some = dec_R5(&in, &t60.v); ws(&in); if (in.p != in.e) t60.some = false; }
return t60;
NEVER(O_R5);
}
// who
static R6 fn10(Ctx *c, O_Int v0) {
(void)v0;
int64_t t61 = 0LL;
int64_t v1 = (v0.some ? v0.v : t61); (void)v1;
Str t63 = call_caller(c);
O_R27 t64; memset(&t64, 0, sizeof t64); { In in = {t63.p, t63.p + t63.n, c->rg, NULL, 0}; t64.some = dec_R27(&in, &t64.v); ws(&in); if (in.p != in.e) t64.some = false; }
O_R27 v2 = t64; (void)v2;
Str t65 = call_metadata(c);
O_R29 t66; memset(&t66, 0, sizeof t66); { In in = {t65.p, t65.p + t65.n, c->rg, NULL, 0}; t66.some = dec_R29(&in, &t66.v); ws(&in); if (in.p != in.e) t66.some = false; }
O_R29 v3 = t66; (void)v3;
Mark t67 = *c->rg;
Str t68 = S("asked");
scratch.n = 0; enc_Int(&scratch, &v1); Str t69 = str_of_buf(c, scratch.p, scratch.n);
scratch.n = 0; enc_O_R27(&scratch, &v2); Str t70 = str_of_buf(c, scratch.p, scratch.n);
bool t71 = true;
scratch.n = 0; enc_Bool(&scratch, &t71); Str t72 = str_of_buf(c, scratch.p, scratch.n);
int64_t t73 = 1LL;
scratch.n = 0; enc_Int(&scratch, &t73); Str t74 = str_of_buf(c, scratch.p, scratch.n);
double t75 = 2.5;
scratch.n = 0; enc_Float(&scratch, &t75); Str t76 = str_of_buf(c, scratch.p, scratch.n);
L_Json t77 = new_L_Json(c, 2);
t77.p[0] = t74;
t77.p[1] = t76;
t77.n = TAKEN(t77) = 2;
scratch.n = 0; enc_L_Json(&scratch, &t77); Str t78 = str_of_buf(c, scratch.p, scratch.n);
R30 t79 = {.f_x = t69, .f_from = t70, .f_ok = t72, .f_list = t78};
scratch.n = 0; enc_R30(&scratch, &t79); Str t80 = str_of_buf(c, scratch.p, scratch.n);
log_say(9, t68, t80);
region_reset(c->rg, &t67);
O_Str t81;
if (v2.some) { R27 v4 = v2.v; (void)v4; 
t81 = v4.f_worker_5f_name;
goto L82;
}
if (!v2.some) { 
t81 = (O_Str){0};
goto L82;
}
__builtin_unreachable();
L82:;
O_Str t83 = t81;
O_Str t84;
if (v2.some) { R27 v5 = v2.v; (void)v5; 
t84 = v5.f_function_5f_id;
goto L85;
}
if (!v2.some) { 
t84 = (O_Str){0};
goto L85;
}
__builtin_unreachable();
L85:;
O_Str t86 = t84;
O_Str t87;
if (v2.some) { R27 v6 = v2.v; (void)v6; 
O_Str t89;
if (v6.f_parent.some) { R28 v7 = v6.f_parent.v; (void)v7; 
t89 = v7.f_function_5f_id;
goto L90;
}
if (!v6.f_parent.some) { 
t89 = (O_Str){0};
goto L90;
}
__builtin_unreachable();
L90:;
t87 = t89;
goto L88;
}
if (!v2.some) { 
t87 = (O_Str){0};
goto L88;
}
__builtin_unreachable();
L88:;
O_Str t91 = t87;
O_Str t92;
if (v3.some) { R29 v8 = v3.v; (void)v8; 
O_Str t94 = {true, v8.f_tenant};
t92 = t94;
goto L93;
}
if (!v3.some) { 
t92 = (O_Str){0};
goto L93;
}
__builtin_unreachable();
L93:;
R6 t95 = {.f_worker = t83, .f_function = t86, .f_parent = t91, .f_tenant = t92};
return t95;
NEVER(R6);
}
// ask
static R6 fn11(Ctx *c) {
Str t96 = S("{\"tenant\":\"acme\"}");
int64_t t97 = 2000LL;
bool t98 = true;
Under t99 = {.metadata = t96, .space = {0}, .queue = {0}, .queued = false, .timeout = t97, .alone = false};
int64_t t100 = 1LL;
O_Int t101 = {true, t100};
R31 t102 = {.f_x = t101};
Pending t103; { under = &t99; size_t t104 = call_begin(c, S("front::who"), &t103);
enc_R31(&tx, &t102);
call_end(t104); }
Reply t105 = call_wait(c, t103);
if (UNLIKELY(!t105.ok)) {
reply_fail(c, t105); }
R6 t106; { In in = {t105.value.p, t105.value.p + t105.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &t106))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t106;
NEVER(R6);
}
// outer
static R6 fn12(Ctx *c) {
int64_t t107 = 0LL;
bool t108 = true;
Under t109 = {.metadata = {0}, .space = {0}, .queue = {0}, .queued = false, .timeout = t107, .alone = false};
Pending t110; { under = &t109; size_t t111 = call_begin(c, S("front::ask"), &t110);
put_lit(&tx, "{}");
call_end(t111); }
Reply t112 = call_wait(c, t110);
if (UNLIKELY(!t112.ok)) {
reply_fail(c, t112); }
R6 t113; { In in = {t112.value.p, t112.value.p + t112.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &t113))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t113;
NEVER(R6);
}
// later
static Str fn13(Ctx *c) {
Str t114 = S("{\"tenant\":\"queued\"}");
Str t115 = S("mail");
int64_t t116 = 0LL;
bool t117 = true;
Under t118 = {.metadata = t114, .space = {0}, .queue = t115, .queued = true, .timeout = t116, .alone = false};
int64_t t119 = 2LL;
O_Int t120 = {true, t119};
R31 t121 = {.f_x = t120};
Pending t122; { under = &t118; size_t t123 = call_begin(c, S("front::who"), &t122);
enc_R31(&tx, &t121);
call_end(t123); }
int64_t t124 = 0LL;
bool t125 = false;
Under t126 = {.metadata = {0}, .space = {0}, .queue = {0}, .queued = false, .timeout = t124, .alone = true};
int64_t t127 = 3LL;
O_Int t128 = {true, t127};
R31 t129 = {.f_x = t128};
Pending t130; { under = &t126; size_t t131 = call_begin(c, S("front::who"), &t130);
enc_R31(&tx, &t129);
call_end(t131); }
Reply t132 = call_wait(c, t122);
if (UNLIKELY(!t132.ok)) {
reply_fail(c, t132); }
R34 t133; { In in = {t132.value.p, t132.value.p + t132.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R34(&in, &t133))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R34 v0 = t133; (void)v0;
Reply t134 = call_wait(c, t130);
if (UNLIKELY(!t134.ok)) {
reply_fail(c, t134); }
Str t135 = S("sent");
log_say(13, t135, (Str){0});
return v0.f_messageReceiptId;
NEVER(Str);
}
// elsewhere
static R6 fn14(Ctx *c) {
Str t136 = S("nowhere");
int64_t t137 = 0LL;
bool t138 = true;
Under t139 = {.metadata = {0}, .space = t136, .queue = {0}, .queued = false, .timeout = t137, .alone = false};
int64_t t140 = 4LL;
O_Int t141 = {true, t140};
R31 t142 = {.f_x = t141};
Pending t143; { under = &t139; size_t t144 = call_begin(c, S("front::who"), &t143);
enc_R31(&tx, &t142);
call_end(t144); }
Reply t145 = call_wait(c, t143);
if (UNLIKELY(!t145.ok)) {
reply_fail(c, t145); }
R6 t146; { In in = {t145.value.p, t145.value.p + t145.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R6(&in, &t146))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
return t146;
NEVER(R6);
}
// Json.get<>
static O_Json fn15(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
E0 t147 = json_kind(c, v0, true);
O_Json t148;
if (t147.tag == 6) { M_Str_Json v2 = t147.u.v6.a0; (void)v2; 
O_Json t150; { Str *at = M_Str_Json_at(&v2, v1); t150.some = at != NULL; if (at) t150.v = *at; }
t148 = t150;
goto L149;
}
if (1) { 
t148 = (O_Json){0};
goto L149;
}
__builtin_unreachable();
L149:;
return t148;
NEVER(O_Json);
}
// observer-1
static char fn16(Ctx *c, R2 v0) {
(void)v0;
if (str_eq(v0.f_id, ({ Str w = S("front"); env_or("III_CONFIG_NAME", (const char *)w.p); }))) {
fn2(c);
}
return 0;
}
// observer-2
static Str fn17(Ctx *c, const R3 *v0) {
(void)v0;
O_R4 t151; memset(&t151, 0, sizeof t151); { In in = {(*v0).f_body.p, (*v0).f_body.p + (*v0).f_body.n, c->rg, NULL, 0}; t151.some = dec_R4(&in, &t151.v); ws(&in); if (in.p != in.e) t151.some = false; }
O_R4 v1 = t151; (void)v1;
bool t152 = fn18(c, v1);
if (t152) {
Str t153 = fn8(c, 400LL, S("an order is { sku, count }"));
return t153;
}
if (v1.some) { R4 v2 = v1.v; (void)v2; 
Str t156 = uuid_text(c);
R5 t157 = {.f_id = t156, .f_sku = v2.f_sku, .f_count = v2.f_count, .f_state = S("new")};
R5 v3 = t157; (void)v3;
scratch.n = 0; enc_R5(&scratch, &v3); Str t158 = str_of_buf(c, scratch.p, scratch.n);
R42 t159 = {.f_key = v3.f_id, .f_scope = S("orders"), .f_value = t158};
Pending t160; { size_t t161 = call_begin(c, S("state::set"), &t160);
enc_R42(&tx, &t159);
call_end(t161); }
Reply t162 = call_wait(c, t160);
if (UNLIKELY(!t162.ok)) {
reply_fail(c, t162); }
R43 t163; { In in = {t162.value.p, t162.value.p + t162.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R43(&in, &t163))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t163);
scratch.n = 0; enc_R5(&scratch, &v3); Str t164 = str_of_buf(c, scratch.p, scratch.n);
R44 t165 = {.f_data = t164, .f_topic = S("front.orders")};
Pending t166; { size_t t167 = call_begin(c, S("queue::publish"), &t166);
enc_R44(&tx, &t165);
call_end(t167); }
Reply t168 = call_wait(c, t166);
if (UNLIKELY(!t168.ok)) {
reply_fail(c, t168); }
Str t169; { In in = {t168.value.p, t168.value.p + t168.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t169))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t169);
R45 t170 = {.f_status_5f_code = 201LL, .f_body = v3};
scratch.n = 0; enc_R45(&scratch, &t170); Str t171 = str_of_buf(c, scratch.p, scratch.n);
return t171;
}
if (!v1.some) { 
Str t172 = fn8(c, 400LL, S("no order"));
return t172;
}
__builtin_unreachable();
NEVER(Str);
}
// Option.is_none<NewOrder>
static bool fn18(Ctx *c, O_R4 v0) {
(void)v0;
return (!v0.some);
NEVER(bool);
}
// observer-3
static Str fn19(Ctx *c, const R3 *v0) {
(void)v0;
Str t173 = S("id");
O_Str t174; { Str *at = M_Str_Str_at(&(*v0).f_path_5f_params, t173); t174.some = at != NULL; if (at) t174.v = *at; }
Str t175 = S("");
Str t177 = (t174.some ? t174.v : t175);
O_R5 t178 = fn9(c, t177);
Str t179;
if (t178.some) { R5 v1 = t178.v; (void)v1; 
R47 t181 = {.f_body = v1};
scratch.n = 0; enc_R47(&scratch, &t181); Str t182 = str_of_buf(c, scratch.p, scratch.n);
t179 = t182;
goto L180;
}
if (!t178.some) { 
Str t183 = fn8(c, 404LL, S("there is no such order"));
t179 = t183;
goto L180;
}
__builtin_unreachable();
L180:;
return t179;
NEVER(Str);
}
// observer-4
static char fn20(Ctx *c, const R5 *v0) {
(void)v0;
R5 t184 = {.f_state = S("packed"), .f_id = (*v0).f_id, .f_sku = (*v0).f_sku, .f_count = (*v0).f_count};
scratch.n = 0; enc_R5(&scratch, &t184); Str t185 = str_of_buf(c, scratch.p, scratch.n);
R42 t186 = {.f_key = (*v0).f_id, .f_scope = S("orders"), .f_value = t185};
Pending t187; { size_t t188 = call_begin(c, S("state::set"), &t187);
enc_R42(&tx, &t186);
call_end(t188); }
Reply t189 = call_wait(c, t187);
if (UNLIKELY(!t189.ok)) {
reply_fail(c, t189); }
R43 t190; { In in = {t189.value.p, t189.value.p + t189.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R43(&in, &t190))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t190);
return 0;
}
// observer-5
static char fn21(Ctx *c, const R51 *v0) {
(void)v0;
Mark t191 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "changed ");
put_raw(&scratch, (*v0).f_key.p, (size_t)(*v0).f_key.n);
Str t192 = str_of_buf(c, scratch.p, scratch.n);
console((const char *)t192.p, (size_t)t192.n); if (!t192.n || t192.p[t192.n - 1] != '\n') console("\n", 1);
region_reset(c->rg, &t191);
return 0;
}
// observer-6
static char fn22(Ctx *c, const R54 *v0) {
(void)v0;
Mark t194 = *c->rg;
scratch.n = 0;
put_lit(&scratch, "tick ");
put_raw(&scratch, (*v0).f_scheduled_5f_time.p, (size_t)(*v0).f_scheduled_5f_time.n);
Str t195 = str_of_buf(c, scratch.p, scratch.n);
console((const char *)t195.p, (size_t)t195.n); if (!t195.n || t195.p[t195.n - 1] != '\n') console("\n", 1);
region_reset(c->rg, &t194);
return 0;
}

static void run6(Ctx *c, Str data, Buf *out) {
  (void)data;
  R1 r = fn6(c); if (LIKELY(!c->err)) { out->n = 0; enc_R1(out, &r); }
}
static void run7(Ctx *c, Str data, Buf *out) {
  R21 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R21(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn7(c, a.f_ms); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run10(Ctx *c, Str data, Buf *out) {
  R31 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R31(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R6 r = fn10(c, a.f_x); if (LIKELY(!c->err)) { out->n = 0; enc_R6(out, &r); }
}
static void run11(Ctx *c, Str data, Buf *out) {
  (void)data;
  R6 r = fn11(c); if (LIKELY(!c->err)) { out->n = 0; enc_R6(out, &r); }
}
static void run12(Ctx *c, Str data, Buf *out) {
  (void)data;
  R6 r = fn12(c); if (LIKELY(!c->err)) { out->n = 0; enc_R6(out, &r); }
}
static void run13(Ctx *c, Str data, Buf *out) {
  (void)data;
  Str r = fn13(c); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run14(Ctx *c, Str data, Buf *out) {
  (void)data;
  R6 r = fn14(c); if (LIKELY(!c->err)) { out->n = 0; enc_R6(out, &r); }
}
static void run16(Ctx *c, Str data, Buf *out) {
  R2 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R2(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R2(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn16(c, a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run17(Ctx *c, Str data, Buf *out) {
  R3 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R3(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R3(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  Str r = fn17(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Json(out, &r); }
}
static void run19(Ctx *c, Str data, Buf *out) {
  R3 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R3(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R3(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  Str r = fn19(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Json(out, &r); }
}
static void run20(Ctx *c, Str data, Buf *out) {
  R5 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R5(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R5(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn20(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run21(Ctx *c, Str data, Buf *out) {
  R51 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R51(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R51(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn21(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run22(Ctx *c, Str data, Buf *out) {
  R54 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R54(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R54(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn22(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run_start(Ctx *c, Str data, Buf *out) { (void)data; if (!c->err) fn3(c); if (!c->err) fn4(c); if (c->fiber) tasks_end(c); out->n = 0; put_lit(out, "null"); }
static const Function life_start = {.id = "front::start", .run = run_start, .calls = true};
static void run_stop(Ctx *c, Str data, Buf *out) { (void)data; if (!c->err) fn5(c); if (c->fiber) tasks_end(c); out->n = 0; put_lit(out, "null"); }
static const Function life_stop = {.id = "front::stop", .run = run_stop, .calls = true};

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"front::settings", "{\"type\":\"registerfunction\",\"id\":\"front::settings\",\"description\":\"The settings as they are now.\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"settings input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\",\"description\":\"Orders larger than this are refused.\"},\"greeting\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"}},\"required\":[\"most\",\"greeting\"],\"title\":\"Config\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"front:Iii_config\",\"place\":{\"memory\":\"Iii_config\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run6, false, false, false, NULL},
  {"front::slow", "{\"type\":\"registerfunction\",\"id\":\"front::slow\",\"description\":\"Takes its time.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"ms\":{\"type\":\"integer\"}},\"required\":[\"ms\"],\"title\":\"slow input\",\"x-iii-args\":[\"ms\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run7, true, false, true, NULL},
  {"front::who", "{\"type\":\"registerfunction\",\"id\":\"front::who\",\"description\":\"Test of who.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"integer\",\"description\":\"0 when it is left out\"}},\"required\":[],\"title\":\"who input\",\"x-iii-args\":[\"x\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"worker\":{\"type\":\"string\"},\"function\":{\"type\":\"string\"},\"parent\":{\"type\":\"string\"},\"tenant\":{\"type\":\"string\"}},\"required\":[],\"title\":\"Seen\"},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run10, false, false, true, NULL},
  {"front::ask", "{\"type\":\"registerfunction\",\"id\":\"front::ask\",\"description\":\"Test of ask.\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"ask input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"worker\":{\"type\":\"string\"},\"function\":{\"type\":\"string\"},\"parent\":{\"type\":\"string\"},\"tenant\":{\"type\":\"string\"}},\"required\":[],\"title\":\"Seen\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"front::who\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run11, true, false, true, NULL},
  {"front::outer", "{\"type\":\"registerfunction\",\"id\":\"front::outer\",\"description\":\"Test of outer.\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"outer input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"worker\":{\"type\":\"string\"},\"function\":{\"type\":\"string\"},\"parent\":{\"type\":\"string\"},\"tenant\":{\"type\":\"string\"}},\"required\":[],\"title\":\"Seen\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"front::ask\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"front::who\",\"from\":{\"function\":\"front::ask\",\"grade\":\"declared\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run12, true, false, true, NULL},
  {"front::later", "{\"type\":\"registerfunction\",\"id\":\"front::later\",\"description\":\"Test of later.\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"later input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"front::who\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run13, true, false, true, NULL},
  {"front::elsewhere", "{\"type\":\"registerfunction\",\"id\":\"front::elsewhere\",\"description\":\"Test of elsewhere.\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"elsewhere input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"worker\":{\"type\":\"string\"},\"function\":{\"type\":\"string\"},\"parent\":{\"type\":\"string\"},\"tenant\":{\"type\":\"string\"}},\"required\":[],\"title\":\"Seen\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"front::who\",\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run14, true, false, true, NULL},
  {"front::observer-1", "{\"type\":\"registerfunction\",\"id\":\"front::observer-1\",\"description\":\"Runs after configuration::on-updated\",\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"configuration::get\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"front:Iii_config\",\"place\":{\"memory\":\"Iii_config\"},\"evidence\":\"in code\"},{\"kind\":\"unknown\",\"function\":\"configuration::get\",\"from\":{\"function\":\"configuration::get\",\"grade\":\"unknown\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[\"nobody says what `configuration::get` does\"]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run16, true, false, false, NULL},
  {"front::observer-2", "{\"type\":\"registerfunction\",\"id\":\"front::observer-2\",\"description\":\"Runs after http::on-request\",\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"state::set\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"queue::publish\",\"evidence\":\"in code\"},{\"kind\":\"unknown\",\"function\":\"queue::publish\",\"from\":{\"function\":\"queue::publish\",\"grade\":\"unknown\"}},{\"kind\":\"unknown\",\"function\":\"state::set\",\"from\":{\"function\":\"state::set\",\"grade\":\"unknown\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[\"nobody says what `queue::publish` does\",\"nobody says what `state::set` does\"]},\"laws\":[],\"throws\":[]},\"response_format\":{}}", run17, true, false, true, NULL},
  {"front::observer-3", "{\"type\":\"registerfunction\",\"id\":\"front::observer-3\",\"description\":\"Runs after http::on-request\",\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"state::get\",\"evidence\":\"in code\"},{\"kind\":\"unknown\",\"function\":\"state::get\",\"from\":{\"function\":\"state::get\",\"grade\":\"unknown\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[\"nobody says what `state::get` does\"]},\"laws\":[],\"throws\":[]},\"response_format\":{}}", run19, true, false, true, NULL},
  {"front::observer-4", "{\"type\":\"registerfunction\",\"id\":\"front::observer-4\",\"description\":\"Runs after queue::on-message\",\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"state::set\",\"evidence\":\"in code\"},{\"kind\":\"unknown\",\"function\":\"state::set\",\"from\":{\"function\":\"state::set\",\"grade\":\"unknown\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[\"nobody says what `state::set` does\"]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run20, true, false, true, NULL},
  {"front::observer-5", "{\"type\":\"registerfunction\",\"id\":\"front::observer-5\",\"description\":\"Runs after state::on-changed\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"front:stdout\",\"place\":{\"file\":\"/dev/stdout\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run21, false, false, true, NULL},
  {"front::observer-6", "{\"type\":\"registerfunction\",\"id\":\"front::observer-6\",\"description\":\"Runs after cron::on-tick\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"front:stdout\",\"place\":{\"file\":\"/dev/stdout\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run22, false, false, true, NULL},
};
static const Observer observers[] = {
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"configuration::on-updated\",\"capture\":[\"output\"]},\"target\":{\"function_id\":\"front::observer-1\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"http::on-request\",\"capture\":[\"output\"],\"args\":{\"method\":\"POST\",\"path\":\"/front/orders\"}},\"target\":{\"function_id\":\"front::observer-2\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"http::on-request\",\"capture\":[\"output\"],\"args\":{\"method\":\"GET\",\"path\":\"/front/orders/:id\"}},\"target\":{\"function_id\":\"front::observer-3\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"queue::on-message\",\"capture\":[\"output\"],\"args\":{\"topic\":\"front.orders\"}},\"target\":{\"function_id\":\"front::observer-4\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"state::on-changed\",\"capture\":[\"output\"],\"filters\":{\"output.scope\":{\"$eq\":\"orders\"}}},\"target\":{\"function_id\":\"front::observer-5\"}}"},
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"cron::on-tick\",\"capture\":[\"output\"],\"args\":{\"expression\":\"* * * * * *\"}},\"target\":{\"function_id\":\"front::observer-6\"}}"},
};
const Part part_front = {"front", functions, 13, observers, 6, write_error, NULL, NULL, true, &life_start, &life_stop};
const Part *const parts[] = {&part_front};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
