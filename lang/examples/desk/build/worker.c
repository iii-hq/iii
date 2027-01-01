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
struct R1 { int64_t f_most; Str f_name; O_Str f_note; };
typedef struct { bool some; R1 v; } O_R1;
typedef struct R4 R4;
struct R4 { Str f_id; };
typedef struct { bool some; Str v; } O_Json;
typedef struct R7 R7;
struct R7 { Str f_id; Str f_name; Str f_description; Str f_schema; R1 f_initial_5f_value; };
typedef struct R11 R11;
struct R11 { Str f_by; Str f_from; Str f_tenant; Str f_text; };
typedef struct R10 R10;
struct R10 { Str f_text; };
typedef struct { Str *p; int64_t n, cap; } L_Json;
typedef struct M_Str_Json M_Str_Json;
MAP(M_Str_Json, Str, Str, hash_str, KEY_STR, FREE_STR)
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { bool a0; } v1; struct { int64_t a0; } v2; struct { double a0; } v3; struct { Str a0; } v4; struct { L_Json a0; } v5; struct { M_Str_Json a0; } v6; } u; };
typedef struct R2 R2;
struct R2 { Str f_id; };
typedef struct R12 R12;
struct R12 { Str f_text; };
static void enc_R4(Buf *b, const R4 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_R4(Buf *b, const R4 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_c(b, '}'); }
static bool dec_Json(In *in, Str *v);
static bool dec_Json(In *in, Str *v) { return get_skip(in, v); }
static void enc_R1(Buf *b, const R1 *v);
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R1(Buf *b, const R1 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"most\":"); enc_Int(b, &v->f_most); if (more) put_c(b, ','); more = true; put_lit(b, "\"name\":"); enc_Str(b, &v->f_name); if (v->f_note.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"note\":"); enc_Str(b, &v->f_note.v); } put_c(b, '}'); }
Str json_over(Ctx *c, Str, Str, int l);
static bool dec_R1(In *in, R1 *v);
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R1(In *in, R1 *v) { v->f_note.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "most", 4)) { if (!dec_Int(in, &v->f_most)) return bad(in, "`most`: a value of the type Int is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "name", 4)) { if (!dec_Str(in, &v->f_name)) return bad(in, "`name`: a value of the type String is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "note", 4)) { if (!dec_O_Str(in, &v->f_note)) return bad(in, "`note`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`most` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`name` is missing"); return true; }
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_O_Str(const O_Str *v); static void move_O_Str(O_Str *v, char **at);
static size_t size_O_Str(const O_Str *v) { size_t s = 0; (void)v; if (v->some) s += size_Str(&v->v); return s; }
static void move_O_Str(O_Str *v, char **at) { (void)v; (void)at; if (v->some) move_Str(&v->v, at); }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_name); s += size_O_Str(&v->f_note); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_name, at); move_O_Str(&v->f_note, at); }
static void enc_R7(Buf *b, const R7 *v);
static void enc_Json(Buf *b, const Str *v);
static void enc_Json(Buf *b, const Str *v) { put_raw(b, v->p, (size_t)v->n); }
static void enc_R7(Buf *b, const R7 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_lit(b, ",\"name\":"); enc_Str(b, &v->f_name); put_lit(b, ",\"description\":"); enc_Str(b, &v->f_description); put_lit(b, ",\"schema\":"); enc_Json(b, &v->f_schema); put_lit(b, ",\"initial_value\":"); enc_R1(b, &v->f_initial_5f_value); put_c(b, '}'); }
static void enc_R10(Buf *b, const R10 *v);
static void enc_R10(Buf *b, const R10 *v) {  put_lit(b, "{\"text\":"); enc_Str(b, &v->f_text); put_c(b, '}'); }
static bool dec_R11(In *in, R11 *v);
static bool dec_R11(In *in, R11 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "by", 2)) { if (!dec_Str(in, &v->f_by)) return bad(in, "`by`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "from", 4)) { if (!dec_Str(in, &v->f_from)) return bad(in, "`from`: a value of the type String is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "text", 4)) { if (!dec_Str(in, &v->f_text)) return bad(in, "`text`: a value of the type String is needed"); seen |= 1ull << 3; continue; } break;
    case 6: if (!memcmp(k.p, "tenant", 6)) { if (!dec_Str(in, &v->f_tenant)) return bad(in, "`tenant`: a value of the type String is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`by` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`from` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`tenant` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`text` is missing"); return true; }
static bool dec_L_Json(In *in, L_Json *v);
static inline L_Json new_L_Json(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Json){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Json(Ctx *c, L_Json *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Json m = new_L_Json(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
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
static bool dec_R12(In *in, R12 *v);
static bool dec_R12(In *in, R12 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "text", 4)) { if (!dec_Str(in, &v->f_text)) return bad(in, "`text`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`text` is missing"); return true; }
static bool dec_R2(In *in, R2 *v);
static bool dec_R2(In *in, R2 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static Table table0; // Iii_config
static R1 fn0(Ctx *c);
static char fn1(Ctx *c);
static char fn2(Ctx *c);
static Str fn3(Ctx *c, Str v0);
static O_Json fn4(Ctx *c, Str v0, Str v1);
static char fn5(Ctx *c, R2 v0);

// iii_config
static R1 fn0(Ctx *c) {
O_R1 t1; { R1 *at = table_get((&table0), S("")); t1.some = at != NULL; if (at) t1.v = *at; }
O_Str t2 = (O_Str){0};
R1 t3 = {.f_most = 5LL, .f_name = S("desk"), .f_note = t2};
return (t1.some ? t1.v : t3);
NEVER(R1);
}
// iii_config_read
static char fn1(Ctx *c) {
Str t5 = ({ Str w = S("desk"); env_or("III_CONFIG_NAME", (const char *)w.p); });
R4 t6 = {.f_id = t5};
Pending t7; { size_t t8 = call_begin(c, S("configuration::get"), &t7);
enc_R4(&tx, &t6);
call_end(t8); }
Reply t9 = call_wait(c, t7);
if (UNLIKELY(!t9.ok)) {
reply_fail(c, t9); }
Str t10; { In in = {t9.value.p, t9.value.p + t9.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t10))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
Str v0 = t10; (void)v0;
O_Str t11 = (O_Str){0};
R1 t12 = {.f_most = 5LL, .f_name = S("desk"), .f_note = t11};
scratch.n = 0; enc_R1(&scratch, &t12); Str t13 = str_of_buf(c, scratch.p, scratch.n);
Str v1 = t13; (void)v1;
Str t14 = S("json_over");
O_Json t15 = fn4(c, v0, S("value"));
Str t16 = S("null");
Str t18 = (t15.some ? t15.v : t16);
Str t20 = json_over(c, t18, v1, 4);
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
static char fn2(Ctx *c) {
Str t28 = ({ Str w = S("desk"); env_or("III_CONFIG_NAME", (const char *)w.p); });
scratch.n = 0;
Str t29 = str_of_buf(c, scratch.p, scratch.n);
Str t30 = S("{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\",\"description\":\"The most that one letter holds.\"},\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"}},\"title\":\"Config\"}");
O_Str t31 = (O_Str){0};
R1 t32 = {.f_most = 5LL, .f_name = S("desk"), .f_note = t31};
R7 t33 = {.f_id = t28, .f_name = S("desk"), .f_description = t29, .f_schema = t30, .f_initial_5f_value = t32};
Pending t34; { size_t t35 = call_begin(c, S("configuration::ensure"), &t34);
enc_R7(&tx, &t33);
call_end(t35); }
Reply t36 = call_wait(c, t34);
if (UNLIKELY(!t36.ok)) {
reply_fail(c, t36); }
Str t37; { In in = {t36.value.p, t36.value.p + t36.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_Json(&in, &t37))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
(void)(t37);
fn1(c);
return 0;
}
// letter
static Str fn3(Ctx *c, Str v0) {
(void)v0;
R1 t39 = fn0(c);
if ((v0.n > t39.f_most)) {
return S("too long");
}
Str t40 = S("{\"tenant\":\"acme\"}");
int64_t t41 = 500LL;
bool t42 = true;
Under t43 = {.metadata = t40, .space = {0}, .queue = {0}, .queued = false, .timeout = t41, .alone = false};
R10 t44 = {.f_text = v0};
Pending t45; { under = &t43; size_t t46 = call_begin(c, S("clerk::sign"), &t45);
enc_R10(&tx, &t44);
call_end(t46); }
Reply t47 = call_wait(c, t45);
if (UNLIKELY(!t47.ok)) {
reply_fail(c, t47); }
R11 t48; { In in = {t47.value.p, t47.value.p + t47.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &t48))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R11 v1 = t48; (void)v1;
scratch.n = 0;
put_raw(&scratch, v1.f_by.p, (size_t)v1.f_by.n);
put_lit(&scratch, " ");
put_raw(&scratch, v1.f_from.p, (size_t)v1.f_from.n);
put_lit(&scratch, " ");
put_raw(&scratch, v1.f_tenant.p, (size_t)v1.f_tenant.n);
Str t49 = str_of_buf(c, scratch.p, scratch.n);
return t49;
NEVER(Str);
}
// Json.get<>
static O_Json fn4(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
E0 t50 = json_kind(c, v0, true);
O_Json t51;
if (t50.tag == 6) { M_Str_Json v2 = t50.u.v6.a0; (void)v2; 
O_Json t53; { Str *at = M_Str_Json_at(&v2, v1); t53.some = at != NULL; if (at) t53.v = *at; }
t51 = t53;
goto L52;
}
if (1) { 
t51 = (O_Json){0};
goto L52;
}
__builtin_unreachable();
L52:;
return t51;
NEVER(O_Json);
}
// observer-1
static char fn5(Ctx *c, R2 v0) {
(void)v0;
if (str_eq(v0.f_id, ({ Str w = S("desk"); env_or("III_CONFIG_NAME", (const char *)w.p); }))) {
fn1(c);
}
return 0;
}

static void run3(Ctx *c, Str data, Buf *out) {
  R12 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R12(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn3(c, a.f_text); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run5(Ctx *c, Str data, Buf *out) {
  R2 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R2(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R2(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn5(c, a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
static void run_start(Ctx *c, Str data, Buf *out) { (void)data; if (!c->err) fn2(c); if (c->fiber) tasks_end(c); out->n = 0; put_lit(out, "null"); }
static const Function life_start = {.id = "desk::start", .run = run_start, .calls = true};
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  }
}

static const Function functions[] = {
  {"desk::letter", "{\"type\":\"registerfunction\",\"id\":\"desk::letter\",\"description\":\"Lets the clerk sign a letter.\",\"request_format\":{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"],\"title\":\"letter input\",\"x-iii-args\":[\"text\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"desk:Iii_config\",\"place\":{\"memory\":\"Iii_config\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"clerk::sign\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"clerk:Seen\",\"place\":{\"memory\":\"Seen\"},\"from\":{\"function\":\"clerk::sign\",\"grade\":\"confirmed\"}},{\"kind\":\"read\",\"name\":\"clerk:Seen\",\"place\":{\"memory\":\"Seen\"},\"from\":{\"function\":\"clerk::sign\",\"grade\":\"confirmed\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run3, true, false, false, NULL},
  {"desk::observer-1", "{\"type\":\"registerfunction\",\"id\":\"desk::observer-1\",\"description\":\"Runs after configuration::on-updated\",\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"configuration::get\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"desk:Iii_config\",\"place\":{\"memory\":\"Iii_config\"},\"evidence\":\"in code\"},{\"kind\":\"unknown\",\"function\":\"configuration::get\",\"from\":{\"function\":\"configuration::get\",\"grade\":\"unknown\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[\"nobody says what `configuration::get` does\"]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run5, true, false, false, NULL},
};
static const Observer observers[] = {
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"configuration::on-updated\",\"capture\":[\"output\"]},\"target\":{\"function_id\":\"desk::observer-1\"}}"},
};
const Part part_desk = {"desk", functions, 2, observers, 1, write_error, NULL, NULL, false, &life_start, NULL};
const Part *const parts[] = {&part_desk};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
