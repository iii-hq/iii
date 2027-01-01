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
typedef struct { Str *p; int64_t n, cap; } L_Json;
typedef struct M_Str_Json M_Str_Json;
MAP(M_Str_Json, Str, Str, hash_str, KEY_STR, FREE_STR)
typedef struct E4 E4;
struct E4 { int32_t tag; union { char none; struct { bool a0; } v1; struct { int64_t a0; } v2; struct { double a0; } v3; struct { Str a0; } v4; struct { L_Json a0; } v5; struct { M_Str_Json a0; } v6; } u; };
typedef struct { Str *p; int64_t n, cap; } L_Str;
typedef struct { bool some; Str v; } O_Json;
typedef struct E1 E1;
struct E1 { int32_t tag; union { char none; struct { Str a0; Str a1; } v0; } u; };
typedef struct R2 R2;
struct R2 { Str f_value; bool f_missing; };
typedef struct E0 E0;
struct E0 { int32_t tag; union { char none; struct { Str a0; O_Json a1; } v0; struct { O_Json a0; Str a1; } v1; struct { Str a0; int64_t a1; } v2; struct { Str a0; int64_t a1; } v3; struct { O_Json a0; Str a1; } v4; struct { Str a0; } v5; } u; };
typedef struct R1 R1;
typedef struct { R1 *p; int64_t n, cap; } L_R1;
typedef struct R1 R1;
struct R1 { int64_t f_op_5f_index; Str f_code; Str f_message; Str f_doc_5f_url; };
typedef struct R21 R21;
struct R21 { Str f_value; L_R1 f_errors; };
typedef struct E0 E0;
typedef struct { E0 *p; int64_t n, cap; } L_E0;
typedef struct E3 E3;
struct E3 { int32_t tag; union { char none; } u; };
typedef struct R25 R25;
struct R25 { Str f_type; E3 f_event_5f_type; Str f_scope; Str f_key; O_Json f_old_5f_value; Str f_new_5f_value; int64_t f_order; };
typedef struct E2 E2;
struct E2 { int32_t tag; union { char none; struct { Str a0; } v0; struct { int64_t a0; int64_t a1; } v1; struct { int64_t a0; } v2; struct { Str a0; } v3; } u; };
typedef struct { bool some; int64_t v; } O_Int;
typedef struct R26 R26;
struct R26 { Str f_type; E3 f_event_5f_type; Str f_scope; Str f_key; O_Json f_old_5f_value; Str f_new_5f_value; int64_t f_order; };
typedef struct R32 R32;
struct R32 { O_Json f_old_5f_value; Str f_new_5f_value; };
typedef struct R36 R36;
struct R36 { O_Json f_old_5f_value; Str f_new_5f_value; L_R1 f_errors; };
typedef struct R38 R38;
struct R38 { bool f_swapped; O_Json f_current; };
typedef struct { bool some; bool v; } O_Bool;
typedef struct R41 R41;
struct R41 { L_Str f_keys; };
typedef struct R43 R43;
struct R43 { L_Str f_groups; };
typedef struct R45 R45;
typedef struct { R45 *p; int64_t n, cap; } L_R45;
typedef struct R45 R45;
struct R45 { Str f_name; int64_t f_keys; };
typedef struct R46 R46;
struct R46 { L_R45 f_scopes; };
typedef struct R3 R3;
typedef struct { R3 *p; int64_t n, cap; } L_R3;
typedef struct R3 R3;
struct R3 { Str f_key; Str f_value; O_Int f_omitted_5f_bytes; };
typedef struct { bool some; Str v; } O_Str;
typedef struct R48 R48;
struct R48 { L_R3 f_entries; O_Str f_next_5f_cursor; int64_t f_total; int64_t f_order; };
typedef struct { bool some; L_Str v; } O_L_Str;
typedef struct R33 R33;
struct R33 { Str f_scope; Str f_key; Str f_value; };
typedef struct R34 R34;
struct R34 { Str f_scope; Str f_key; };
typedef struct R35 R35;
struct R35 { Str f_scope; Str f_key; };
typedef struct R37 R37;
struct R37 { Str f_scope; Str f_key; L_E0 f_ops; };
typedef struct R39 R39;
struct R39 { Str f_scope; Str f_key; O_Json f_expected; Str f_value; O_Bool f_create; };
typedef struct R40 R40;
struct R40 { Str f_scope; };
typedef struct R42 R42;
struct R42 { Str f_scope; };
typedef struct R49 R49;
struct R49 { Str f_scope; O_Str f_cursor; O_Int f_limit; O_Str f_prefix; O_L_Str f_keys; O_Bool f_reverse; };
static bool dec_L_Json(In *in, L_Json *v);
static bool dec_Json(In *in, Str *v);
static bool dec_Json(In *in, Str *v) { return get_skip(in, v); }
static inline L_Json new_L_Json(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Json){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Json(Ctx *c, L_Json *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Json m = new_L_Json(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_Json(In *in, L_Json *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Json(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Json(in, &x)) return false; push_L_Json(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_M_Str_Json(In *in, M_Str_Json *v);
static bool dec_M_Str_Json(In *in, M_Str_Json *v) { memset(v, 0, sizeof *v); if (!take(in, '{')) return bad(in, "an object is needed"); if (take(in, '}')) return true; do { Str t; Str k; Str x; if (!get_str(in, &t) || !take(in, ':')) return bad(in, "a key is needed"); k = t; if (!dec_Json(in, &x)) return false; M_Str_Json_set(in->rg, v, k, x); } while (take(in, ',')); return take(in, '}') || bad(in, "an object does not end"); }
static E4 json_kind(Ctx *c, Str s, bool deep) {
  E4 v; memset(&v, 0, sizeof v); In in_ = {s.p, s.p + s.n, c->rg, NULL, 0}, *in = &in_; ws(in); char h = in->p < in->e ? *in->p : 'n';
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
static inline L_Str new_L_Str(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(Str)); *h = 0; return (L_Str){(Str *)(h + 1), 0, cap}; }
static inline void push_L_Str(Ctx *c, L_Str *l, Str v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_Str m = new_L_Str(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(Str) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(Str)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static int order_M_Str_Json(const void *a, const void *b) { Str x = *(const Str *)a, y = *(const Str *)b; return str_cmp(x, y); }
static L_Str keys_M_Str_Json(Ctx *c, const M_Str_Json *m) { L_Str l = new_L_Str(c, m->n + 1); if (m->zero) l.p[l.n++] = (Str)(Str){"", 0}; for (int64_t i = 0; i < m->cap; i++) if (!FREE_STR(m->s[i].k)) l.p[l.n++] = m->s[i].k; TAKEN(l) = l.n; qsort(l.p, (size_t)l.n, sizeof *l.p, order_M_Str_Json); return l; }
static size_t size_M_Str_Json(const M_Str_Json *v); static void move_M_Str_Json(M_Str_Json *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_Json(const Str *v); static void move_Json(Str *v, char **at);
static size_t size_Json(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Json(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_M_Str_Json(const M_Str_Json *v) { size_t s = 0; (void)v; s = ((size_t)v->cap * sizeof *v->s + 7) & ~(size_t)7; for (int64_t i = 0; i < v->cap; i++) if (!FREE_STR(v->s[i].k)) { s += size_Str(&v->s[i].k); s += size_Json(&v->s[i].v);  } if (v->zero) s += size_Json(&v->v0); return s; }
static void move_M_Str_Json(M_Str_Json *v, char **at) { (void)v; (void)at; M_Str_Json_slot *p = (M_Str_Json_slot *)(void *)*at; memcpy(p, v->s, (size_t)v->cap * sizeof *p); v->s = p; *at += ((size_t)v->cap * sizeof *p + 7) & ~(size_t)7; for (int64_t i = 0; i < v->cap; i++) if (!FREE_STR(p[i].k)) { move_Str(&p[i].k, at); move_Json(&p[i].v, at);  } if (v->zero) move_Json(&v->v0, at); }
static void enc_M_Str_Json(Buf *b, const M_Str_Json *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Json(Buf *b, const Str *v);
static void enc_Json(Buf *b, const Str *v) { put_raw(b, v->p, (size_t)v->n); }
static void enc_M_Str_Json(Buf *b, const M_Str_Json *v) { Region r = {0}; Ctx c = {.rg = &r}; L_Str l = keys_M_Str_Json(&c, v); put_c(b, '{'); for (int64_t i = 0; i < l.n; i++) { if (i) put_c(b, ','); enc_Str(b, &l.p[i]); put_c(b, ':'); enc_Json(b, M_Str_Json_at(v, l.p[i])); } put_c(b, '}'); region_drop(&r); }
static void enc_L_Json(Buf *b, const L_Json *v);
static void enc_L_Json(Buf *b, const L_Json *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Json(b, &v->p[i]); } put_c(b, ']'); }
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static inline L_R1 new_L_R1(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R1)); *h = 0; return (L_R1){(R1 *)(h + 1), 0, cap}; }
static inline void push_L_R1(Ctx *c, L_R1 *l, R1 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R1 m = new_L_R1(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R1) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R1)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R26(Buf *b, const R26 *v);
static void enc_E3(Buf *b, const E3 *v);
static void enc_E3(Buf *b, const E3 *v) { switch (v->tag) {
  case 0: put_lit(b, "\"state:created\""); break;
  case 1: put_lit(b, "\"state:updated\""); break;
  case 2: put_lit(b, "\"state:deleted\""); break;
  } }
static void enc_R26(Buf *b, const R26 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"type\":"); enc_Str(b, &v->f_type); if (more) put_c(b, ','); more = true; put_lit(b, "\"event_type\":"); enc_E3(b, &v->f_event_5f_type); if (more) put_c(b, ','); more = true; put_lit(b, "\"scope\":"); enc_Str(b, &v->f_scope); if (more) put_c(b, ','); more = true; put_lit(b, "\"key\":"); enc_Str(b, &v->f_key); if (v->f_old_5f_value.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"old_value\":"); enc_Json(b, &v->f_old_5f_value.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"new_value\":"); enc_Json(b, &v->f_new_5f_value); if (more) put_c(b, ','); more = true; put_lit(b, "\"order\":"); enc_Int(b, &v->f_order); put_c(b, '}'); }
static bool same_Json(const Str *a, const Str *b);
static bool same_Json(const Str *a, const Str *b) { return json_same(*a, *b); }
static size_t size_L_Str(const L_Str *v); static void move_L_Str(L_Str *v, char **at);
static size_t size_L_Str(const L_Str *v) { size_t s = 0; (void)v; s = 8 + (((size_t)v->n * sizeof(Str) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) s += size_Str(&v->p[i]); return s; }
static void move_L_Str(L_Str *v, char **at) { (void)v; (void)at; *(int64_t *)(void *)*at = v->n; Str *p = (Str *)(void *)(*at + 8); if (v->n) memcpy(p, v->p, (size_t)v->n * sizeof(Str)); v->p = p; v->cap = v->n; *at += 8 + (((size_t)v->n * sizeof(Str) + 7) & ~(size_t)7); for (int64_t i = 0; i < v->n; i++) move_Str(&v->p[i], at); }
static inline L_R45 new_L_R45(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R45)); *h = 0; return (L_R45){(R45 *)(h + 1), 0, cap}; }
static inline void push_L_R45(Ctx *c, L_R45 *l, R45 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R45 m = new_L_R45(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R45) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R45)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static inline L_R3 new_L_R3(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R3)); *h = 0; return (L_R3){(R3 *)(h + 1), 0, cap}; }
static inline void push_L_R3(Ctx *c, L_R3 *l, R3 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R3 m = new_L_R3(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R3) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R3)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_R26(In *in, R26 *v);
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static bool dec_O_Json(In *in, O_Json *v);
static bool dec_O_Json(In *in, O_Json *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Json(in, &v->v); }
static bool dec_E3(In *in, E3 *v);
static bool dec_E3(In *in, E3 *v) { if (in->depth > 128) return bad(in, "this is nested too deep"); in->depth++; Str k; bool open = take(in, '{'); if (!get_str(in, &k)) return bad(in, "a variant is needed"); if (open && !take(in, ':')) return bad(in, "`:` is missing");
  if (!open && str_eq(k, S("state:created"))) { v->tag = 0; in->depth--; return true; }
  if (!open && str_eq(k, S("state:updated"))) { v->tag = 1; in->depth--; return true; }
  if (!open && str_eq(k, S("state:deleted"))) { v->tag = 2; in->depth--; return true; }
  return bad(in, "no such variant"); }
static bool dec_R26(In *in, R26 *v) { v->f_old_5f_value.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 3; continue; } break;
    case 4: if (!memcmp(k.p, "type", 4)) { if (!dec_Str(in, &v->f_type)) return bad(in, "`type`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 2; continue; } if (!memcmp(k.p, "order", 5)) { if (!dec_Int(in, &v->f_order)) return bad(in, "`order`: a value of the type Int is needed"); seen |= 1ull << 6; continue; } break;
    case 9: if (!memcmp(k.p, "old_value", 9)) { if (!dec_O_Json(in, &v->f_old_5f_value)) return bad(in, "`old_value`: a value of the type Option<Json> is needed"); seen |= 1ull << 4; continue; } if (!memcmp(k.p, "new_value", 9)) { if (!dec_Json(in, &v->f_new_5f_value)) return bad(in, "`new_value`: a value of the type Json is needed"); seen |= 1ull << 5; continue; } break;
    case 10: if (!memcmp(k.p, "event_type", 10)) { if (!dec_E3(in, &v->f_event_5f_type)) return bad(in, "`event_type`: a value of the type Change is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`type` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`event_type` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 5 & 1)) return bad(in, "`new_value` is missing"); if (!(seen >> 6 & 1)) return bad(in, "`order` is missing"); return true; }
static void enc_R25(Buf *b, const R25 *v);
static void enc_R25(Buf *b, const R25 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"type\":"); enc_Str(b, &v->f_type); if (more) put_c(b, ','); more = true; put_lit(b, "\"event_type\":"); enc_E3(b, &v->f_event_5f_type); if (more) put_c(b, ','); more = true; put_lit(b, "\"scope\":"); enc_Str(b, &v->f_scope); if (more) put_c(b, ','); more = true; put_lit(b, "\"key\":"); enc_Str(b, &v->f_key); if (v->f_old_5f_value.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"old_value\":"); enc_Json(b, &v->f_old_5f_value.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"new_value\":"); enc_Json(b, &v->f_new_5f_value); if (more) put_c(b, ','); more = true; put_lit(b, "\"order\":"); enc_Int(b, &v->f_order); put_c(b, '}'); }
static bool dec_R33(In *in, R33 *v);
static bool dec_R33(In *in, R33 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "value", 5)) { if (!dec_Json(in, &v->f_value)) return bad(in, "`value`: a value of the type Json is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`value` is missing"); return true; }
static void enc_R32(Buf *b, const R32 *v);
static void enc_R32(Buf *b, const R32 *v) { bool more = false; put_c(b, '{'); if (v->f_old_5f_value.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"old_value\":"); enc_Json(b, &v->f_old_5f_value.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"new_value\":"); enc_Json(b, &v->f_new_5f_value); put_c(b, '}'); }
static bool dec_R34(In *in, R34 *v);
static bool dec_R34(In *in, R34 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); return true; }
static void enc_O_Json(Buf *b, const O_Json *v);
static void enc_O_Json(Buf *b, const O_Json *v) { if (v->some) enc_Json(b, &v->v); else put_lit(b, "null"); }
static bool dec_R35(In *in, R35 *v);
static bool dec_R35(In *in, R35 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); return true; }
static bool dec_R37(In *in, R37 *v);
static bool dec_L_E0(In *in, L_E0 *v);
static bool dec_E0(In *in, E0 *v);
static bool dec_E0_0(In *in, E0 *v) { (*v).u.v0.a1.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_Str(in, &(*v).u.v0.a0)) return bad(in, "`path`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "value", 5)) { if (!dec_O_Json(in, &(*v).u.v0.a1)) return bad(in, "`value`: a value of the type Option<Json> is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`path` is missing"); return true; }
static bool dec_E0_1(In *in, E0 *v) { (*v).u.v1.a0.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_O_Json(in, &(*v).u.v1.a0)) return bad(in, "`path`: a value of the type Option<Json> is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "value", 5)) { if (!dec_Json(in, &(*v).u.v1.a1)) return bad(in, "`value`: a value of the type Json is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 1 & 1)) return bad(in, "`value` is missing"); return true; }
static bool dec_E0_2(In *in, E0 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "by", 2)) { if (!dec_Int(in, &(*v).u.v2.a1)) return bad(in, "`by`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_Str(in, &(*v).u.v2.a0)) return bad(in, "`path`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`path` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`by` is missing"); return true; }
static bool dec_E0_3(In *in, E0 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "by", 2)) { if (!dec_Int(in, &(*v).u.v3.a1)) return bad(in, "`by`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_Str(in, &(*v).u.v3.a0)) return bad(in, "`path`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`path` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`by` is missing"); return true; }
static bool dec_E0_4(In *in, E0 *v) { (*v).u.v4.a0.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_O_Json(in, &(*v).u.v4.a0)) return bad(in, "`path`: a value of the type Option<Json> is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "value", 5)) { if (!dec_Json(in, &(*v).u.v4.a1)) return bad(in, "`value`: a value of the type Json is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 1 & 1)) return bad(in, "`value` is missing"); return true; }
static bool dec_E0_5(In *in, E0 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "path", 4)) { if (!dec_Str(in, &(*v).u.v5.a0)) return bad(in, "`path`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`path` is missing"); return true; }
static bool dec_E0(In *in, E0 *v) { if (in->depth > 128) return bad(in, "this is nested too deep"); Str all, k, x; if (!take(in, '{')) return bad(in, "an object is needed"); in->p--; if (!get_skip(in, &all)) return false; In one = {all.p, all.p + all.n, in->rg, NULL, 0}; bool found = false;
  if (take(&one, '{') && !take(&one, '}')) do { if (!get_str(&one, &k) || !take(&one, ':')) break; if (str_eq(k, S("type"))) { found = get_str(&one, &x); break; } if (!get_skip(&one, NULL)) break; } while (take(&one, ','));
  if (!found) return bad(in, "`type` is missing"); In sub = {all.p, all.p + all.n, in->rg, NULL, in->depth + 1}, *out = in; in = &sub; bool ok = false;
  if (str_eq(x, S("set"))) { v->tag = 0; ok = dec_E0_0(in, v); if (!ok) bad(out, sub.why); return ok; }
  if (str_eq(x, S("merge"))) { v->tag = 1; ok = dec_E0_1(in, v); if (!ok) bad(out, sub.why); return ok; }
  if (str_eq(x, S("increment"))) { v->tag = 2; ok = dec_E0_2(in, v); if (!ok) bad(out, sub.why); return ok; }
  if (str_eq(x, S("decrement"))) { v->tag = 3; ok = dec_E0_3(in, v); if (!ok) bad(out, sub.why); return ok; }
  if (str_eq(x, S("append"))) { v->tag = 4; ok = dec_E0_4(in, v); if (!ok) bad(out, sub.why); return ok; }
  if (str_eq(x, S("remove"))) { v->tag = 5; ok = dec_E0_5(in, v); if (!ok) bad(out, sub.why); return ok; }
  return bad(out, "no such variant"); }
static inline L_E0 new_L_E0(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(E0)); *h = 0; return (L_E0){(E0 *)(h + 1), 0, cap}; }
static inline void push_L_E0(Ctx *c, L_E0 *l, E0 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_E0 m = new_L_E0(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(E0) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(E0)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static bool dec_L_E0(In *in, L_E0 *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_E0(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { E0 x; if (!dec_E0(in, &x)) return false; push_L_E0(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_R37(In *in, R37 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "ops", 3)) { if (!dec_L_E0(in, &v->f_ops)) return bad(in, "`ops`: a value of the type Op[] is needed"); seen |= 1ull << 2; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`ops` is missing"); return true; }
static void enc_R36(Buf *b, const R36 *v);
static void enc_L_R1(Buf *b, const L_R1 *v);
static void enc_R1(Buf *b, const R1 *v);
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"op_index\":"); enc_Int(b, &v->f_op_5f_index); put_lit(b, ",\"code\":"); enc_Str(b, &v->f_code); put_lit(b, ",\"message\":"); enc_Str(b, &v->f_message); put_lit(b, ",\"doc_url\":"); enc_Str(b, &v->f_doc_5f_url); put_c(b, '}'); }
static void enc_L_R1(Buf *b, const L_R1 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R1(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R36(Buf *b, const R36 *v) { bool more = false; put_c(b, '{'); if (v->f_old_5f_value.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"old_value\":"); enc_Json(b, &v->f_old_5f_value.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"new_value\":"); enc_Json(b, &v->f_new_5f_value); if (more) put_c(b, ','); more = true; put_lit(b, "\"errors\":"); enc_L_R1(b, &v->f_errors); put_c(b, '}'); }
static bool dec_R39(In *in, R39 *v);
static bool dec_O_Bool(In *in, O_Bool *v);
static bool dec_Bool(In *in, bool *v);
static bool dec_Bool(In *in, bool *v) { return get_bool(in, v); }
static bool dec_O_Bool(In *in, O_Bool *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Bool(in, &v->v); }
static bool dec_R39(In *in, R39 *v) { v->f_create.some = false; v->f_expected.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "key", 3)) { if (!dec_Str(in, &v->f_key)) return bad(in, "`key`: a value of the type String is needed"); seen |= 1ull << 1; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "value", 5)) { if (!dec_Json(in, &v->f_value)) return bad(in, "`value`: a value of the type Json is needed"); seen |= 1ull << 3; continue; } break;
    case 6: if (!memcmp(k.p, "create", 6)) { if (!dec_O_Bool(in, &v->f_create)) return bad(in, "`create`: a value of the type Option<Bool> is needed"); seen |= 1ull << 4; continue; } break;
    case 8: if (!memcmp(k.p, "expected", 8)) { if (!dec_O_Json(in, &v->f_expected)) return bad(in, "`expected`: a value of the type Option<Json> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`key` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`value` is missing"); return true; }
static void enc_R38(Buf *b, const R38 *v);
static void enc_Bool(Buf *b, const bool *v);
static void enc_Bool(Buf *b, const bool *v) { if (*v) put_lit(b, "true"); else put_lit(b, "false"); }
static void enc_R38(Buf *b, const R38 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"swapped\":"); enc_Bool(b, &v->f_swapped); if (v->f_current.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"current\":"); enc_Json(b, &v->f_current.v); } put_c(b, '}'); }
static bool dec_R40(In *in, R40 *v);
static bool dec_R40(In *in, R40 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); return true; }
static bool dec_R42(In *in, R42 *v);
static bool dec_R42(In *in, R42 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); return true; }
static void enc_R41(Buf *b, const R41 *v);
static void enc_L_Str(Buf *b, const L_Str *v);
static void enc_L_Str(Buf *b, const L_Str *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_Str(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R41(Buf *b, const R41 *v) {  put_lit(b, "{\"keys\":"); enc_L_Str(b, &v->f_keys); put_c(b, '}'); }
static void enc_R43(Buf *b, const R43 *v);
static void enc_R43(Buf *b, const R43 *v) {  put_lit(b, "{\"groups\":"); enc_L_Str(b, &v->f_groups); put_c(b, '}'); }
static void enc_R46(Buf *b, const R46 *v);
static void enc_L_R45(Buf *b, const L_R45 *v);
static void enc_R45(Buf *b, const R45 *v);
static void enc_R45(Buf *b, const R45 *v) {  put_lit(b, "{\"name\":"); enc_Str(b, &v->f_name); put_lit(b, ",\"keys\":"); enc_Int(b, &v->f_keys); put_c(b, '}'); }
static void enc_L_R45(Buf *b, const L_R45 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R45(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R46(Buf *b, const R46 *v) {  put_lit(b, "{\"scopes\":"); enc_L_R45(b, &v->f_scopes); put_c(b, '}'); }
static bool dec_R49(In *in, R49 *v);
static bool dec_O_L_Str(In *in, O_L_Str *v);
static bool dec_L_Str(In *in, L_Str *v);
static bool dec_L_Str(In *in, L_Str *v) { Ctx c = {.rg = in->rg}; if (in->depth > 128) return bad(in, "this is nested too deep"); if (!take(in, '[')) return bad(in, "a list is needed"); *v = new_L_Str(&c, 8); if (take(in, ']')) return true; in->depth++;
  do { Str x; if (!dec_Str(in, &x)) return false; push_L_Str(&c, v, x); } while (take(in, ',')); in->depth--; return take(in, ']') || bad(in, "a list does not end"); }
static bool dec_O_L_Str(In *in, O_L_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_L_Str(in, &v->v); }
static bool dec_O_Int(In *in, O_Int *v);
static bool dec_O_Int(In *in, O_Int *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Int(in, &v->v); }
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R49(In *in, R49 *v) { v->f_reverse.some = false; v->f_keys.some = false; v->f_prefix.some = false; v->f_limit.some = false; v->f_cursor.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 4: if (!memcmp(k.p, "keys", 4)) { if (!dec_O_L_Str(in, &v->f_keys)) return bad(in, "`keys`: a value of the type Option<String[]> is needed"); seen |= 1ull << 4; continue; } break;
    case 5: if (!memcmp(k.p, "scope", 5)) { if (!dec_Str(in, &v->f_scope)) return bad(in, "`scope`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "limit", 5)) { if (!dec_O_Int(in, &v->f_limit)) return bad(in, "`limit`: a value of the type Option<Int> is needed"); seen |= 1ull << 2; continue; } break;
    case 6: if (!memcmp(k.p, "cursor", 6)) { if (!dec_O_Str(in, &v->f_cursor)) return bad(in, "`cursor`: a value of the type Option<String> is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "prefix", 6)) { if (!dec_O_Str(in, &v->f_prefix)) return bad(in, "`prefix`: a value of the type Option<String> is needed"); seen |= 1ull << 3; continue; } break;
    case 7: if (!memcmp(k.p, "reverse", 7)) { if (!dec_O_Bool(in, &v->f_reverse)) return bad(in, "`reverse`: a value of the type Option<Bool> is needed"); seen |= 1ull << 5; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`scope` is missing"); return true; }
static void enc_R48(Buf *b, const R48 *v);
static void enc_L_R3(Buf *b, const L_R3 *v);
static void enc_R3(Buf *b, const R3 *v);
static void enc_R3(Buf *b, const R3 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"key\":"); enc_Str(b, &v->f_key); if (more) put_c(b, ','); more = true; put_lit(b, "\"value\":"); enc_Json(b, &v->f_value); if (v->f_omitted_5f_bytes.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"omitted_bytes\":"); enc_Int(b, &v->f_omitted_5f_bytes.v); } put_c(b, '}'); }
static void enc_L_R3(Buf *b, const L_R3 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R3(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R48(Buf *b, const R48 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"entries\":"); enc_L_R3(b, &v->f_entries); if (v->f_next_5f_cursor.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"next_cursor\":"); enc_Str(b, &v->f_next_5f_cursor.v); } if (more) put_c(b, ','); more = true; put_lit(b, "\"total\":"); enc_Int(b, &v->f_total); if (more) put_c(b, ','); more = true; put_lit(b, "\"order\":"); enc_Int(b, &v->f_order); put_c(b, '}'); }
static Table table0; // State
static Table table1; // Order
static Str fn0(Ctx *c, Str v0);
static bool fn1(Ctx *c, Str v0);
static bool fn2(Ctx *c, Str v0);
static M_Str_Json fn3(Ctx *c, Str v0);
static bool fn4(Ctx *c, Str v0);
static L_Str fn5(Ctx *c, O_Json v0);
static L_Str fn6(Ctx *c, L_Json v0);
static L_Str fn7(Ctx *c, Str v0, L_Str v1);
static M_Str_Json fn8(Ctx *c, Str v0);
static Str fn9(Ctx *c, Str v0, L_Str v1, int64_t v2, M_Str_Json v3);
static Str fn10(Ctx *c, Str v0);
static Str fn11(Ctx *c, Str v0, Str v1, Str v2);
static Str fn12(Ctx *c, Str v0, L_Str v1, int64_t v2, Str v3);
static Str fn13(Ctx *c, Str v0, Str v1, int64_t v2, Str v3);
static Str fn14(Ctx *c, Str v0, const R2 *v1, Str v2, int64_t v3);
static M_Str_Json fn15(Ctx *c, Str v0, Str v1, Str v2, Str v3);
static Str fn16(Ctx *c, const R2 *v0, const E0 *v1);
static R21 fn17(Ctx *c, O_Json v0, L_E0 v1);
static Str fn18(Ctx *c, O_Json v0, L_E0 v1);
static R25 fn19(Ctx *c, Str v0, E3 v1, Str v2, Str v3, O_Json v4, Str v5, int64_t v6);
static char fn20(Ctx *c, Str v0);
static char fn21(Ctx *c, Str v0);
static int64_t fn22(Ctx *c);
static char fn23(Ctx *c, E3 v0, Str v1, Str v2, O_Json v3, Str v4);
static char fn24(Ctx *c, Str v0, Str v1, O_Json v2, Str v3);
static R32 fn25(Ctx *c, Str v0, Str v1, Str v2);
static O_Json fn26(Ctx *c, Str v0, Str v1);
static O_Json fn27(Ctx *c, Str v0, Str v1);
static R36 fn28(Ctx *c, Str v0, Str v1, L_E0 v2);
static R38 fn29(Ctx *c, Str v0, Str v1, O_Json v2, Str v3, O_Bool v4);
static L_Json fn30(Ctx *c, Str v0);
static R41 fn31(Ctx *c, Str v0);
static R43 fn32(Ctx *c);
static R46 fn33(Ctx *c);
static R48 fn34(Ctx *c, Str v0, O_Str v1, O_Int v2, O_Str v3, O_L_Str v4, O_Bool v5);
typedef struct { char none; } t311env;
static inline Str t311key(Ctx *c, t311env *env, Str v1) { (void)env; 
return v1;
NEVER(Str); }
static inline uint64_t t311num(Ctx *c, t311env *env, Str e, int j) { (void)j; Str k = t311key(c, env, e); return 0; }
static inline bool t311less(Ctx *c, t311env *env, Str a, Str b) { Str x = t311key(c, env, a), y = t311key(c, env, b); { int o = str_cmp(x, y); if (o) return o < 0; } return false; }
#define t311K(e, j) t311num(c, env, e, j)
#define t311L(a, b) t311less(c, env, a, b)
SORT(t311sort, Str, t311env, 0, t311K, t311L)
typedef struct { char none; } t361env;
static inline Str t361key(Ctx *c, t361env *env, Str v16) { (void)env; 
return v16;
NEVER(Str); }
static inline uint64_t t361num(Ctx *c, t361env *env, Str e, int j) { (void)j; Str k = t361key(c, env, e); return 0; }
static inline bool t361less(Ctx *c, t361env *env, Str a, Str b) { Str x = t361key(c, env, a), y = t361key(c, env, b); { int o = str_cmp(x, y); if (o) return o < 0; } return false; }
#define t361K(e, j) t361num(c, env, e, j)
#define t361L(a, b) t361less(c, env, a, b)
SORT(t361sort, Str, t361env, 0, t361K, t361L)

// kind
static Str fn0(Ctx *c, Str v0) {
(void)v0;
E4 t1 = json_kind(c, v0, false);
Str t2;
if (t1.tag == 0) { 
t2 = S("null");
goto L3;
}
if (t1.tag == 1) { 
t2 = S("boolean");
goto L3;
}
if (t1.tag == 2) { 
t2 = S("number");
goto L3;
}
if (t1.tag == 3) { 
t2 = S("number");
goto L3;
}
if (t1.tag == 4) { 
t2 = S("string");
goto L3;
}
if (t1.tag == 5) { 
t2 = S("array");
goto L3;
}
if (t1.tag == 6) { 
t2 = S("object");
goto L3;
}
__builtin_unreachable();
L3:;
return t2;
NEVER(Str);
}
// is_object
static bool fn1(Ctx *c, Str v0) {
(void)v0;
E4 t4 = json_kind(c, v0, false);
bool t5;
if (t4.tag == 6) { 
t5 = true;
goto L6;
}
if (1) { 
t5 = false;
goto L6;
}
__builtin_unreachable();
L6:;
return t5;
NEVER(bool);
}
// is_text
static bool fn2(Ctx *c, Str v0) {
(void)v0;
E4 t7 = json_kind(c, v0, false);
bool t8;
if (t7.tag == 4) { 
t8 = true;
goto L9;
}
if (1) { 
t8 = false;
goto L9;
}
__builtin_unreachable();
L9:;
return t8;
NEVER(bool);
}
// fields
static M_Str_Json fn3(Ctx *c, Str v0) {
(void)v0;
E4 t10 = json_kind(c, v0, true);
M_Str_Json t11;
if (t10.tag == 6) { M_Str_Json v1 = t10.u.v6.a0; (void)v1; 
t11 = v1;
goto L12;
}
if (1) { 
t11 = (M_Str_Json){0};
goto L12;
}
__builtin_unreachable();
L12:;
return t11;
NEVER(M_Str_Json);
}
// polluted
static bool fn4(Ctx *c, Str v0) {
(void)v0;
return ((str_eq(v0, S("__proto__")) || str_eq(v0, S("constructor"))) || str_eq(v0, S("prototype")));
NEVER(bool);
}
// steps
static L_Str fn5(Ctx *c, O_Json v0) {
(void)v0;
Str t13;
if (!v0.some) { 
L_Str t15 = new_L_Str(c, 1);
t15.n = TAKEN(t15) = 0;
return t15;
}
if (v0.some) { Str v1 = v0.v; (void)v1; 
t13 = v1;
goto L14;
}
__builtin_unreachable();
L14:;
Str v2 = t13; (void)v2;
E4 t16 = json_kind(c, v2, true);
L_Str t17;
if (t16.tag == 4) { Str v3 = t16.u.v4.a0; (void)v3; 
bool t19 = str_eq(v3, S(""));
L_Str t20;
if (t19 == true) { 
L_Str t22 = new_L_Str(c, 1);
t22.n = TAKEN(t22) = 0;
t20 = t22;
goto L21;
}
if (t19 == false) { 
L_Str t23 = new_L_Str(c, 1);
t23.p[0] = v3;
t23.n = TAKEN(t23) = 1;
t20 = t23;
goto L21;
}
__builtin_unreachable();
L21:;
t17 = t20;
goto L18;
}
if (t16.tag == 5) { L_Json v4 = t16.u.v5.a0; (void)v4; 
L_Str t24 = fn6(c, v4);
if (UNLIKELY(c->err)) { L_Str x_ = {0}; return x_; }
t17 = t24;
goto L18;
}
if (1) { 
E1 t25; t25.tag = 0; t25.u.v0.a0 = S("invalid_path"); t25.u.v0.a1 = S("A path is a text or a list of them");
E1 *t25e = alloc(c, sizeof *t25e); *t25e = t25; c->err = 2; c->errv = t25e; { L_Str x_ = {0}; return x_; }
}
__builtin_unreachable();
L18:;
return t17;
NEVER(L_Str);
}
// texts
static L_Str fn6(Ctx *c, L_Json v0) {
(void)v0;
L_Str t26 = new_L_Str(c, 1);
t26.n = TAKEN(t26) = 0;
L_Str v1 = t26; (void)v1;
for (int64_t t27 = 0; t27 < v0.n; t27++) { Str v2 = v0.p[t27]; (void)v2;

E4 t28 = json_kind(c, v2, true);
if (t28.tag == 4) { Str v3 = t28.u.v4.a0; (void)v3; 
push_L_Str(c, &v1, v3);
goto L30;
}
if (1) { 
E1 t31; t31.tag = 0; t31.u.v0.a0 = S("invalid_path"); t31.u.v0.a1 = S("A path is a text or a list of them");
E1 *t31e = alloc(c, sizeof *t31e); *t31e = t31; c->err = 2; c->errv = t31e; { L_Str x_ = {0}; return x_; }
}
__builtin_unreachable();
L30:;
}
return v1;
NEVER(L_Str);
}
// checked
static L_Str fn7(Ctx *c, Str v0, L_Str v1) {
(void)v0;
(void)v1;
if ((v1.n > 32LL)) {
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".path.too_deep");
Str t33 = str_of_buf(c, scratch.p, scratch.n);
scratch.n = 0;
put_lit(&scratch, "Path depth ");
enc_Int(&scratch, &v1.n);
put_lit(&scratch, " exceeds maximum of 32");
Str t35 = str_of_buf(c, scratch.p, scratch.n);
E1 t36; t36.tag = 0; t36.u.v0.a0 = t33; t36.u.v0.a1 = t35;
E1 *t36e = alloc(c, sizeof *t36e); *t36e = t36; c->err = 2; c->errv = t36e; { L_Str x_ = {0}; return x_; }
}
Mark t37 = *c->rg;
for (int64_t t38 = 0; t38 < v1.n; t38++) { Str v2 = v1.p[t38]; (void)v2;

Mark t39 = *c->rg;
if (str_eq(v2, S(""))) {
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".path.empty_segment");
Str t40 = str_of_buf(c, scratch.p, scratch.n);
E1 t41; t41.tag = 0; t41.u.v0.a0 = t40; t41.u.v0.a1 = S("Path contains an empty segment");
E1 *t41e = alloc(c, sizeof *t41e); *t41e = t41; c->err = 2; c->errv = t41e; { L_Str x_ = {0}; return x_; }
}
if ((v2.n > 256LL)) {
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".path.segment_too_long");
Str t43 = str_of_buf(c, scratch.p, scratch.n);
scratch.n = 0;
put_lit(&scratch, "Path segment of ");
enc_Int(&scratch, &v2.n);
put_lit(&scratch, " bytes exceeds maximum of 256");
Str t45 = str_of_buf(c, scratch.p, scratch.n);
E1 t46; t46.tag = 0; t46.u.v0.a0 = t43; t46.u.v0.a1 = t45;
E1 *t46e = alloc(c, sizeof *t46e); *t46e = t46; c->err = 2; c->errv = t46e; { L_Str x_ = {0}; return x_; }
}
bool t47 = fn4(c, v2);
if (t47) {
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".path.proto_polluted");
Str t48 = str_of_buf(c, scratch.p, scratch.n);
scratch.n = 0;
put_lit(&scratch, "Path segment '");
put_raw(&scratch, v2.p, (size_t)v2.n);
put_lit(&scratch, "' is not allowed (prototype pollution).");
Str t49 = str_of_buf(c, scratch.p, scratch.n);
E1 t50; t50.tag = 0; t50.u.v0.a0 = t48; t50.u.v0.a1 = t49;
E1 *t50e = alloc(c, sizeof *t50e); *t50e = t50; c->err = 2; c->errv = t50e; { L_Str x_ = {0}; return x_; }
}
region_reset(c->rg, &t39);
}
region_reset(c->rg, &t37);
return v1;
NEVER(L_Str);
}
// mergeable
static M_Str_Json fn8(Ctx *c, Str v0) {
(void)v0;
E4 t52 = json_kind(c, v0, true);
M_Str_Json t53;
if (t52.tag == 6) { M_Str_Json v1 = t52.u.v6.a0; (void)v1; 
t53 = v1;
goto L54;
}
if (1) { 
E1 t55; t55.tag = 0; t55.u.v0.a0 = S("merge.value.not_an_object"); t55.u.v0.a1 = S("Merge value must be a JSON object");
E1 *t55e = alloc(c, sizeof *t55e); *t55e = t55; c->err = 2; c->errv = t55e; { M_Str_Json x_ = {0}; return x_; }
}
__builtin_unreachable();
L54:;
M_Str_Json v2 = t53; (void)v2;
if ((v2.n > 1024LL)) {
scratch.n = 0;
put_lit(&scratch, "Merge value has ");
enc_Int(&scratch, &v2.n);
put_lit(&scratch, " top-level keys, exceeds maximum of 1024");
Str t58 = str_of_buf(c, scratch.p, scratch.n);
E1 t59; t59.tag = 0; t59.u.v0.a0 = S("merge.value.too_many_keys"); t59.u.v0.a1 = t58;
E1 *t59e = alloc(c, sizeof *t59e); *t59e = t59; c->err = 2; c->errv = t59e; { M_Str_Json x_ = {0}; return x_; }
}
Mark t60 = *c->rg;
L_Str t61 = keys_M_Str_Json(c, &v2);
for (int64_t t62 = 0; t62 < t61.n; t62++) { Str v3 = t61.p[t62]; (void)v3;

Mark t63 = *c->rg;
bool t64 = fn4(c, v3);
if (t64) {
scratch.n = 0;
put_lit(&scratch, "Merge value top-level key \"");
put_raw(&scratch, v3.p, (size_t)v3.n);
put_lit(&scratch, "\" is a prototype-pollution sink");
Str t65 = str_of_buf(c, scratch.p, scratch.n);
E1 t66; t66.tag = 0; t66.u.v0.a0 = S("merge.value.proto_polluted"); t66.u.v0.a1 = t65;
E1 *t66e = alloc(c, sizeof *t66e); *t66e = t66; c->err = 2; c->errv = t66e; { M_Str_Json x_ = {0}; return x_; }
}
region_reset(c->rg, &t63);
}
region_reset(c->rg, &t60);
if ((json_depth(v0) > 16LL)) {
int64_t t68 = json_depth(v0);
scratch.n = 0;
put_lit(&scratch, "Merge value JSON nesting depth ");
enc_Int(&scratch, &t68);
put_lit(&scratch, " exceeds maximum of 16");
Str t69 = str_of_buf(c, scratch.p, scratch.n);
E1 t70; t70.tag = 0; t70.u.v0.a0 = S("merge.value.too_deep"); t70.u.v0.a1 = t69;
E1 *t70e = alloc(c, sizeof *t70e); *t70e = t70; c->err = 2; c->errv = t70e; { M_Str_Json x_ = {0}; return x_; }
}
return v2;
NEVER(M_Str_Json);
}
// merged
static Str fn9(Ctx *c, Str v0, L_Str v1, int64_t v2, M_Str_Json v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
M_Str_Json t71 = fn3(c, v0);
M_Str_Json t72 = t71; { char *at = alloc(c, size_M_Str_Json(&t72)); move_M_Str_Json(&t72, &at); }
M_Str_Json v4 = t72; (void)v4;
if ((v2 == v1.n)) {
L_Str t74 = keys_M_Str_Json(c, &v3);
for (int64_t t75 = 0; t75 < t74.n; t75++) { Str v5 = t74.p[t75]; (void)v5;

O_Json t76; { Str *at = M_Str_Json_at(&v3, v5); t76.some = at != NULL; if (at) t76.v = *at; }
Str t77 = S("null");
Str t79 = (t76.some ? t76.v : t77);
M_Str_Json_set(c->rg, &v4, (v5.p ? v5 : S("")), t79);
}
} else {
Str t80 = v1.p[idx(c, v2, v1.n, 83)];
Str t81 = v1.p[idx(c, v2, v1.n, 83)];
O_Json t82; { Str *at = M_Str_Json_at(&v4, t81); t82.some = at != NULL; if (at) t82.v = *at; }
Str t83 = S("null");
Str t85 = (t82.some ? t82.v : t83);
int64_t t86 = i_add(c, v2, 1LL, 83);
Str t87 = fn9(c, t85, v1, t86, v3);
M_Str_Json_set(c->rg, &v4, (t80.p ? t80 : S("")), t87);
}
scratch.n = 0; enc_M_Str_Json(&scratch, &v4); Str t88 = str_of_buf(c, scratch.p, scratch.n);
return t88;
NEVER(Str);
}
// one
static Str fn10(Ctx *c, Str v0) {
(void)v0;
bool t89 = fn2(c, v0);
Str t90;
if (t89 == true) { 
t90 = v0;
goto L91;
}
if (t89 == false) { 
L_Json t92 = new_L_Json(c, 1);
t92.p[0] = v0;
t92.n = TAKEN(t92) = 1;
scratch.n = 0; enc_L_Json(&scratch, &t92); Str t93 = str_of_buf(c, scratch.p, scratch.n);
t90 = t93;
goto L91;
}
__builtin_unreachable();
L91:;
return t90;
NEVER(Str);
}
// appended
static Str fn11(Ctx *c, Str v0, Str v1, Str v2) {
(void)v0;
(void)v1;
(void)v2;
E4 t94 = json_kind(c, v0, true);
Str t95;
if (t94.tag == 5) { L_Json v3 = t94.u.v5.a0; (void)v3; 
L_Json v4 = v3; (void)v4;
push_L_Json(c, &v4, v1);
scratch.n = 0; enc_L_Json(&scratch, &v4); Str t97 = str_of_buf(c, scratch.p, scratch.n);
t95 = t97;
goto L96;
}
if (t94.tag == 4) { Str v5 = t94.u.v4.a0; (void)v5; 
E4 t98 = json_kind(c, v1, true);
Str t99;
if (t98.tag == 4) { Str v6 = t98.u.v4.a0; (void)v6; 
scratch.n = 0;
put_raw(&scratch, v5.p, (size_t)v5.n);
put_raw(&scratch, v6.p, (size_t)v6.n);
Str t101 = str_of_buf(c, scratch.p, scratch.n);
scratch.n = 0; enc_Str(&scratch, &t101); Str t102 = str_of_buf(c, scratch.p, scratch.n);
t99 = t102;
goto L100;
}
if (1) { 
Str t103 = fn0(c, v1);
scratch.n = 0;
put_lit(&scratch, "Expected string append value at path '");
put_raw(&scratch, v2.p, (size_t)v2.n);
put_lit(&scratch, "', got ");
put_raw(&scratch, t103.p, (size_t)t103.n);
put_lit(&scratch, ".");
Str t104 = str_of_buf(c, scratch.p, scratch.n);
E1 t105; t105.tag = 0; t105.u.v0.a0 = S("append.type_mismatch"); t105.u.v0.a1 = t104;
E1 *t105e = alloc(c, sizeof *t105e); *t105e = t105; c->err = 2; c->errv = t105e; { Str x_ = {0}; return x_; }
}
__builtin_unreachable();
L100:;
t95 = t99;
goto L96;
}
if (t94.tag == 0) { 
Str t106 = fn10(c, v1);
t95 = t106;
goto L96;
}
if (1) { 
Str t107 = fn0(c, v0);
scratch.n = 0;
put_lit(&scratch, "Cannot append at path '");
put_raw(&scratch, v2.p, (size_t)v2.n);
put_lit(&scratch, "': target is ");
put_raw(&scratch, t107.p, (size_t)t107.n);
put_lit(&scratch, ", expected array, string, null, or missing field.");
Str t108 = str_of_buf(c, scratch.p, scratch.n);
E1 t109; t109.tag = 0; t109.u.v0.a0 = S("append.type_mismatch"); t109.u.v0.a1 = t108;
E1 *t109e = alloc(c, sizeof *t109e); *t109e = t109; c->err = 2; c->errv = t109e; { Str x_ = {0}; return x_; }
}
__builtin_unreachable();
L96:;
return t95;
NEVER(Str);
}
// append_at
static Str fn12(Ctx *c, Str v0, L_Str v1, int64_t v2, Str v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
M_Str_Json t110 = fn3(c, v0);
M_Str_Json t111 = t110; { char *at = alloc(c, size_M_Str_Json(&t111)); move_M_Str_Json(&t111, &at); }
M_Str_Json v4 = t111; (void)v4;
Str v5 = v1.p[idx(c, v2, v1.n, 106)]; (void)v5;
O_Json t112; { Str *at = M_Str_Json_at(&v4, v5); t112.some = at != NULL; if (at) t112.v = *at; }
O_Json v6 = t112; (void)v6;
if ((i_add(c, v2, 1LL, 108) < v1.n)) {
Str t114 = S("null");
Str t116 = (v6.some ? v6.v : t114);
int64_t t117 = i_add(c, v2, 1LL, 109);
Str t118 = fn12(c, t116, v1, t117, v3);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
M_Str_Json_set(c->rg, &v4, (v5.p ? v5 : S("")), t118);
} else {
Str t119;
if (v6.some) { Str v7 = v6.v; (void)v7; 
Str t121 = fn11(c, v7, v3, v5);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
t119 = t121;
goto L120;
}
if (!v6.some) { 
bool t122 = (v2 == 0LL);
Str t123;
if (t122 == true) { 
Str t125 = fn10(c, v3);
t123 = t125;
goto L124;
}
if (t122 == false) { 
L_Json t126 = new_L_Json(c, 1);
t126.p[0] = v3;
t126.n = TAKEN(t126) = 1;
scratch.n = 0; enc_L_Json(&scratch, &t126); Str t127 = str_of_buf(c, scratch.p, scratch.n);
t123 = t127;
goto L124;
}
__builtin_unreachable();
L124:;
t119 = t123;
goto L120;
}
__builtin_unreachable();
L120:;
M_Str_Json_set(c->rg, &v4, (v5.p ? v5 : S("")), t119);
}
scratch.n = 0; enc_M_Str_Json(&scratch, &v4); Str t128 = str_of_buf(c, scratch.p, scratch.n);
return t128;
NEVER(Str);
}
// added
static Str fn13(Ctx *c, Str v0, Str v1, int64_t v2, Str v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
E4 t129 = json_kind(c, v1, false);
Str t130;
if (t129.tag == 2) { int64_t v4 = t129.u.v2.a0; (void)v4; 
int64_t t132 = i_add(c, v4, v2, 120);
scratch.n = 0; enc_Int(&scratch, &t132); Str t133 = str_of_buf(c, scratch.p, scratch.n);
t130 = t133;
goto L131;
}
if (t129.tag == 3) { double v5 = t129.u.v3.a0; (void)v5; 
double t135 = (v5 + ((double)v2));
scratch.n = 0; enc_Float(&scratch, &t135); Str t136 = str_of_buf(c, scratch.p, scratch.n);
t130 = t136;
goto L131;
}
if (1) { 
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".not_number");
Str t137 = str_of_buf(c, scratch.p, scratch.n);
Str t138 = fn0(c, v1);
scratch.n = 0;
put_lit(&scratch, "Expected number at path '");
put_raw(&scratch, v3.p, (size_t)v3.n);
put_lit(&scratch, "', got ");
put_raw(&scratch, t138.p, (size_t)t138.n);
put_lit(&scratch, ".");
Str t139 = str_of_buf(c, scratch.p, scratch.n);
E1 t140; t140.tag = 0; t140.u.v0.a0 = t137; t140.u.v0.a1 = t139;
E1 *t140e = alloc(c, sizeof *t140e); *t140e = t140; c->err = 2; c->errv = t140e; { Str x_ = {0}; return x_; }
}
__builtin_unreachable();
L131:;
return t130;
NEVER(Str);
}
// count
static Str fn14(Ctx *c, Str v0, const R2 *v1, Str v2, int64_t v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
bool t141 = str_eq(v2, S(""));
L_Str t142;
if (t141 == true) { 
L_Str t144 = new_L_Str(c, 1);
t144.n = TAKEN(t144) = 0;
t142 = t144;
goto L143;
}
if (t141 == false) { 
L_Str t145 = new_L_Str(c, 1);
t145.p[0] = v2;
t145.n = TAKEN(t145) = 1;
t142 = t145;
goto L143;
}
__builtin_unreachable();
L143:;
L_Str t146 = fn7(c, v0, t142);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
(void)(t146);
if (str_eq(v2, S(""))) {
Str t147;
if ((*v1).f_missing == true) { 
scratch.n = 0; enc_Int(&scratch, &v3); Str t149 = str_of_buf(c, scratch.p, scratch.n);
t147 = t149;
goto L148;
}
if ((*v1).f_missing == false) { 
Str t150 = fn13(c, v0, (*v1).f_value, v3, S("root"));
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
t147 = t150;
goto L148;
}
__builtin_unreachable();
L148:;
return t147;
}
M_Str_Json t151 = fn15(c, v0, v0, (*v1).f_value, v2);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
M_Str_Json t152 = t151; { char *at = alloc(c, size_M_Str_Json(&t152)); move_M_Str_Json(&t152, &at); }
M_Str_Json v4 = t152; (void)v4;
O_Json t153; { Str *at = M_Str_Json_at(&v4, v2); t153.some = at != NULL; if (at) t153.v = *at; }
Str t154;
if (t153.some) { Str v5 = t153.v; (void)v5; 
Str t156 = fn13(c, v0, v5, v3, v2);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
t154 = t156;
goto L155;
}
if (!t153.some) { 
scratch.n = 0; enc_Int(&scratch, &v3); Str t157 = str_of_buf(c, scratch.p, scratch.n);
t154 = t157;
goto L155;
}
__builtin_unreachable();
L155:;
M_Str_Json_set(c->rg, &v4, (v2.p ? v2 : S("")), t154);
scratch.n = 0; enc_M_Str_Json(&scratch, &v4); Str t158 = str_of_buf(c, scratch.p, scratch.n);
return t158;
NEVER(Str);
}
// object_for
static M_Str_Json fn15(Ctx *c, Str v0, Str v1, Str v2, Str v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
E4 t159 = json_kind(c, v2, true);
M_Str_Json t160;
if (t159.tag == 6) { M_Str_Json v4 = t159.u.v6.a0; (void)v4; 
t160 = v4;
goto L161;
}
if (1) { 
scratch.n = 0;
put_raw(&scratch, v0.p, (size_t)v0.n);
put_lit(&scratch, ".target_not_object");
Str t162 = str_of_buf(c, scratch.p, scratch.n);
Str t163 = fn0(c, v2);
scratch.n = 0;
put_lit(&scratch, "Cannot ");
put_raw(&scratch, v1.p, (size_t)v1.n);
put_lit(&scratch, " at path '");
put_raw(&scratch, v3.p, (size_t)v3.n);
put_lit(&scratch, "': target is ");
put_raw(&scratch, t163.p, (size_t)t163.n);
put_lit(&scratch, ", expected object.");
Str t164 = str_of_buf(c, scratch.p, scratch.n);
E1 t165; t165.tag = 0; t165.u.v0.a0 = t162; t165.u.v0.a1 = t164;
E1 *t165e = alloc(c, sizeof *t165e); *t165e = t165; c->err = 2; c->errv = t165e; { M_Str_Json x_ = {0}; return x_; }
}
__builtin_unreachable();
L161:;
return t160;
NEVER(M_Str_Json);
}
// applied
static Str fn16(Ctx *c, const R2 *v0, const E0 *v1) {
(void)v0;
(void)v1;
if ((*v1).tag == 0) { Str v2 = (*v1).u.v0.a0; (void)v2; O_Json v3 = (*v1).u.v0.a1; (void)v3; 
if (str_eq(v2, S(""))) {
Str t168 = S("null");
return (v3.some ? v3.v : t168);
}
L_Str t170 = new_L_Str(c, 1);
t170.p[0] = v2;
t170.n = TAKEN(t170) = 1;
L_Str t171 = fn7(c, S("set"), t170);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
(void)(t171);
M_Str_Json t172 = fn15(c, S("set"), S("set"), (*v0).f_value, v2);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
M_Str_Json t173 = t172; { char *at = alloc(c, size_M_Str_Json(&t173)); move_M_Str_Json(&t173, &at); }
M_Str_Json v4 = t173; (void)v4;
Str t174 = S("null");
Str t176 = (v3.some ? v3.v : t174);
M_Str_Json_set(c->rg, &v4, (v2.p ? v2 : S("")), t176);
scratch.n = 0; enc_M_Str_Json(&scratch, &v4); Str t177 = str_of_buf(c, scratch.p, scratch.n);
return t177;
}
if ((*v1).tag == 1) { O_Json v5 = (*v1).u.v1.a0; (void)v5; Str v6 = (*v1).u.v1.a1; (void)v6; 
L_Str t178 = fn5(c, v5);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
L_Str t179 = fn7(c, S("merge"), t178);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
L_Str v7 = t179; (void)v7;
M_Str_Json t180 = fn8(c, v6);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
M_Str_Json v8 = t180; (void)v8;
bool t183 = (v7.n == 0LL); if (t183) { bool t182 = fn1(c, (*v0).f_value);
 t183 = !(t182); }
if (t183) {
return (*v0).f_value;
}
Str t184 = fn9(c, (*v0).f_value, v7, 0LL, v8);
return t184;
}
if ((*v1).tag == 2) { Str v9 = (*v1).u.v2.a0; (void)v9; int64_t v10 = (*v1).u.v2.a1; (void)v10; 
Str t185 = fn14(c, S("increment"), &(*v0), v9, v10);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
return t185;
}
if ((*v1).tag == 3) { Str v11 = (*v1).u.v3.a0; (void)v11; int64_t v12 = (*v1).u.v3.a1; (void)v12; 
int64_t t186 = i_sub(c, 0, v12, 154);
Str t187 = fn14(c, S("decrement"), &(*v0), v11, t186);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
return t187;
}
if ((*v1).tag == 4) { O_Json v13 = (*v1).u.v4.a0; (void)v13; Str v14 = (*v1).u.v4.a1; (void)v14; 
L_Str t188 = fn5(c, v13);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
L_Str t189 = fn7(c, S("append"), t188);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
L_Str v15 = t189; (void)v15;
if ((v15.n == 0LL)) {
Str t191;
if ((*v0).f_missing == true) { 
t191 = S("null");
goto L192;
}
if ((*v0).f_missing == false) { 
t191 = (*v0).f_value;
goto L192;
}
__builtin_unreachable();
L192:;
Str t193 = fn11(c, t191, v14, S("root"));
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
return t193;
}
bool t194 = fn1(c, (*v0).f_value);
if (!(t194)) {
Str t195 = S(", ");
scratch.n = 0; for (int64_t i = 0; i < v15.n; i++) { if (i) put_raw(&scratch, t195.p, (size_t)t195.n); put_raw(&scratch, v15.p[i].p, (size_t)v15.p[i].n); } Str t196 = str_of_buf(c, scratch.p, scratch.n);
Str t197 = fn0(c, (*v0).f_value);
scratch.n = 0;
put_lit(&scratch, "Cannot append at path '[");
put_raw(&scratch, t196.p, (size_t)t196.n);
put_lit(&scratch, "]': target is ");
put_raw(&scratch, t197.p, (size_t)t197.n);
put_lit(&scratch, ", expected object.");
Str t198 = str_of_buf(c, scratch.p, scratch.n);
E1 t199; t199.tag = 0; t199.u.v0.a0 = S("append.target_not_object"); t199.u.v0.a1 = t198;
E1 *t199e = alloc(c, sizeof *t199e); *t199e = t199; c->err = 2; c->errv = t199e; { Str x_ = {0}; return x_; }
}
Str t200 = fn12(c, (*v0).f_value, v15, 0LL, v14);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
return t200;
}
if ((*v1).tag == 5) { Str v16 = (*v1).u.v5.a0; (void)v16; 
if (str_eq(v16, S(""))) {
return S("null");
}
L_Str t201 = new_L_Str(c, 1);
t201.p[0] = v16;
t201.n = TAKEN(t201) = 1;
L_Str t202 = fn7(c, S("remove"), t201);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
(void)(t202);
M_Str_Json t203 = fn15(c, S("remove"), S("remove"), (*v0).f_value, v16);
if (UNLIKELY(c->err)) { Str x_ = {0}; return x_; }
M_Str_Json t204 = t203; { char *at = alloc(c, size_M_Str_Json(&t204)); move_M_Str_Json(&t204, &at); }
M_Str_Json v17 = t204; (void)v17;
bool t205 = M_Str_Json_delete(&v17, v16);
(void)(t205);
scratch.n = 0; enc_M_Str_Json(&scratch, &v17); Str t206 = str_of_buf(c, scratch.p, scratch.n);
return t206;
}
__builtin_unreachable();
NEVER(Str);
}
// apply
static R21 fn17(Ctx *c, O_Json v0, L_E0 v1) {
(void)v0;
(void)v1;
Str t207 = S("{}");
Str t209 = (v0.some ? v0.v : t207);
bool t210 = (!v0.some);
R2 t211 = {.f_value = t209, .f_missing = t210};
R2 v2 = t211; (void)v2;
L_R1 t212 = new_L_R1(c, 1);
t212.n = TAKEN(t212) = 0;
L_R1 v3 = t212; (void)v3;
for (int64_t t214 = 0LL, t215 = v1.n; t214 < t215; t214++) { int64_t v4 = t214; (void)v4;

const E0 *t216 = &v1.p[idx(c, v4, v1.n, 176)];
Str t217 = fn16(c, &v2, t216);
Str t218x = t217; int32_t t218 = c->err; void *t218v = c->errv; c->err = 0; (void)t218v;
if (!t218) { Str v5 = t218x; (void)v5; 
R2 t221 = {.f_value = v5, .f_missing = false};
v2 = t221;
goto L220;
}
E1 t222; if (t218 == 2) t222 = *(E1 *)t218v;
if (t218 == 2 && t222.tag == 0) { Str v6 = t222.u.v0.a0; (void)v6; Str v7 = t222.u.v0.a1; (void)v7; 
R1 t223 = {.f_op_5f_index = v4, .f_code = v6, .f_message = v7, .f_doc_5f_url = S("https://workers.iii.dev/workers/iii-state#error-codes")};
push_L_R1(c, &v3, t223);
goto L220;
}
__builtin_unreachable();
L220:;
}
R21 t224 = {.f_value = v2.f_value, .f_errors = v3};
return t224;
NEVER(R21);
}
// after
static Str fn18(Ctx *c, O_Json v0, L_E0 v1) {
(void)v0;
(void)v1;
R21 t225 = fn17(c, v0, v1);
return t225.f_value;
NEVER(Str);
}
// on_changed
static R25 fn19(Ctx *c, Str v0, E3 v1, Str v2, Str v3, O_Json v4, Str v5, int64_t v6) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
(void)v4;
(void)v5;
(void)v6;
R25 t226 = {.f_type = v0, .f_event_5f_type = v1, .f_scope = v2, .f_key = v3, .f_old_5f_value = v4, .f_new_5f_value = v5, .f_order = v6};
return t226;
NEVER(R25);
}
// open_scope
static char fn20(Ctx *c, Str v0) {
(void)v0;
if ((str_eq(v0, S("harness_binding")) || str_eq(v0, S("harness_binding_owner")))) {
E2 t227; t227.tag = 0; t227.u.v0.a0 = v0;
E2 *t227e = alloc(c, sizeof *t227e); *t227e = t227; c->err = 3; c->errv = t227e; { char x_ = {0}; return x_; }
}
return 0;
}
// storable
static char fn21(Ctx *c, Str v0) {
(void)v0;
int64_t v1 = json_depth(v0); (void)v1;
if ((v1 > 122LL)) {
E2 t228; t228.tag = 1; t228.u.v1.a0 = v1; t228.u.v1.a1 = 122LL;
E2 *t228e = alloc(c, sizeof *t228e); *t228e = t228; c->err = 3; c->errv = t228e; { char x_ = {0}; return x_; }
}
return 0;
}
// next
static int64_t fn22(Ctx *c) {
Mark t229 = *c->rg;
O_Int t230; { int64_t *at = table_get((&table1), S("last")); t230.some = at != NULL; if (at) t230.v = *at; }
int64_t t231 = 0LL;
int64_t v0 = (t230.some ? t230.v : t231); (void)v0;
region_reset(c->rg, &t229);
int64_t t233 = now_ms();
int64_t v1 = i_mul(c, t233, 1000LL, 223); (void)v1;
bool t234 = (v1 > v0);
int64_t t235;
if (t234 == true) { 
t235 = v1;
goto L236;
}
if (t234 == false) { 
t235 = i_add(c, v0, 1LL, 224);
goto L236;
}
__builtin_unreachable();
L236:;
int64_t v2 = t235; (void)v2;
Mark t237 = *c->rg;
{ int64_t v = v2; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("last"), at); }
region_reset(c->rg, &t237);
return v2;
NEVER(int64_t);
}
// tell
static char fn23(Ctx *c, E3 v0, Str v1, Str v2, O_Json v3, Str v4) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
(void)v4;
Mark t239 = *c->rg;
int64_t t240 = fn22(c);
R26 t241 = {.f_type = S("state"), .f_event_5f_type = v0, .f_scope = v1, .f_key = v2, .f_old_5f_value = v3, .f_new_5f_value = v4, .f_order = t240};
{ static void *who; if (emit_heard(S("state2::on-changed"), &who)) { size_t at = emit_begin(c, S("state2::on-changed")); enc_R26(&tx, &t241); emit_end(at); } }
region_reset(c->rg, &t239);
return 0;
}
// write_value
static char fn24(Ctx *c, Str v0, Str v1, O_Json v2, Str v3) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
Mark t242 = *c->rg;
Str t244g = v0; Table *t244 = group_at(&table0, t244g, true);
{ Str v = v3; scratch.n = 0; enc_Json(&scratch, &v); table_note(&table0, group_key(c, t244g, v1), &scratch); Str *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_Json(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_Json(at, &rest); table_set(t244, v1, at); }
region_reset(c->rg, &t242);
Mark t245 = *c->rg;
bool t246 = (!v2.some);
E3 t247;
if (t246 == true) { 
E3 t249; t249.tag = 0;
t247 = t249;
goto L248;
}
if (t246 == false) { 
E3 t250; t250.tag = 1;
t247 = t250;
goto L248;
}
__builtin_unreachable();
L248:;
fn23(c, t247, v0, v1, v2, v3);
region_reset(c->rg, &t245);
return 0;
}
// set
static R32 fn25(Ctx *c, Str v0, Str v1, Str v2) {
(void)v0;
(void)v1;
(void)v2;
char t251 = fn20(c, v0);
if (UNLIKELY(c->err)) { R32 x_ = {0}; return x_; }
(void)(t251);
Mark t252 = *c->rg;
char t253 = fn21(c, v2);
if (UNLIKELY(c->err)) { R32 x_ = {0}; return x_; }
(void)(t253);
region_reset(c->rg, &t252);
Str t255g = v0; Table *t255 = group_at(&table0, t255g, false);
O_Json t254; { Str *at = table_get(t255, v1); t254.some = at != NULL; if (at) t254.v = *at; }
O_Json v3 = t254; (void)v3;
Mark t256 = *c->rg;
fn24(c, v0, v1, v3, v2);
region_reset(c->rg, &t256);
R32 t257 = {.f_old_5f_value = v3, .f_new_5f_value = v2};
return t257;
NEVER(R32);
}
// get
static O_Json fn26(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
char t258 = fn20(c, v0);
if (UNLIKELY(c->err)) { O_Json x_ = {0}; return x_; }
(void)(t258);
Str t260g = v0; Table *t260 = group_at(&table0, t260g, false);
O_Json t259; { Str *at = table_get(t260, v1); t259.some = at != NULL; if (at) t259.v = *at; }
return t259;
NEVER(O_Json);
}
// delete
static O_Json fn27(Ctx *c, Str v0, Str v1) {
(void)v0;
(void)v1;
char t261 = fn20(c, v0);
if (UNLIKELY(c->err)) { O_Json x_ = {0}; return x_; }
(void)(t261);
Str t263g = v0; Table *t263 = group_at(&table0, t263g, false);
O_Json t262; { Str *at = table_get(t263, v1); t262.some = at != NULL; if (at) t262.v = *at; }
O_Json v2 = t262; (void)v2;
Mark t264 = *c->rg;
Str t266g = v0; Table *t266 = group_at(&table0, t266g, false);
Str t265k = v1; bool t265 = table_delete(t266, t265k); if (t265) table_note(&table0, group_key(c, t266g, v1), NULL);
group_tidy(&table0, t266g);
(void)(t265);
region_reset(c->rg, &t264);
Mark t267 = *c->rg;
E3 t268; t268.tag = 2;
fn23(c, t268, v0, v1, v2, S("null"));
region_reset(c->rg, &t267);
return v2;
NEVER(O_Json);
}
// update
static R36 fn28(Ctx *c, Str v0, Str v1, L_E0 v2) {
(void)v0;
(void)v1;
(void)v2;
char t269 = fn20(c, v0);
if (UNLIKELY(c->err)) { R36 x_ = {0}; return x_; }
(void)(t269);
Str t271g = v0; Table *t271 = group_at(&table0, t271g, false);
O_Json t270; { Str *at = table_get(t271, v1); t270.some = at != NULL; if (at) t270.v = *at; }
O_Json v3 = t270; (void)v3;
R21 t272 = fn17(c, v3, v2);
R21 v4 = t272; (void)v4;
Str v5 = v4.f_value; (void)v5;
L_R1 v6 = v4.f_errors; (void)v6;
Mark t273 = *c->rg;
char t274 = fn21(c, v5);
if (UNLIKELY(c->err)) { R36 x_ = {0}; return x_; }
(void)(t274);
region_reset(c->rg, &t273);
Mark t275 = *c->rg;
fn24(c, v0, v1, v3, v5);
region_reset(c->rg, &t275);
R36 t276 = {.f_old_5f_value = v3, .f_new_5f_value = v5, .f_errors = v6};
return t276;
NEVER(R36);
}
// compare_and_set
static R38 fn29(Ctx *c, Str v0, Str v1, O_Json v2, Str v3, O_Bool v4) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
(void)v4;
bool t277 = false;
bool v5 = (v4.some ? v4.v : t277); (void)v5;
char t279 = fn20(c, v0);
if (UNLIKELY(c->err)) { R38 x_ = {0}; return x_; }
(void)(t279);
Mark t280 = *c->rg;
char t281 = fn21(c, v3);
if (UNLIKELY(c->err)) { R38 x_ = {0}; return x_; }
(void)(t281);
region_reset(c->rg, &t280);
if ((v5 && !((!v2.some)))) {
E2 t282; t282.tag = 3; t282.u.v3.a0 = S("`create` needs no `expected`");
E2 *t282e = alloc(c, sizeof *t282e); *t282e = t282; c->err = 3; c->errv = t282e; { R38 x_ = {0}; return x_; }
}
Str t284g = v0; Table *t284 = group_at(&table0, t284g, false);
O_Json t283; { Str *at = table_get(t284, v1); t283.some = at != NULL; if (at) t283.v = *at; }
O_Json v6 = t283; (void)v6;
bool t285;
if (v5 == true) { 
t285 = (!v6.some);
goto L286;
}
if (v5 == false) { 
Str t287 = S("null");
Str t289 = (v2.some ? v2.v : t287);
Str t290 = S("null");
Str t292 = (v6.some ? v6.v : t290);
t285 = same_Json(&t289, &t292);
goto L286;
}
__builtin_unreachable();
L286:;
bool v7 = t285; (void)v7;
if (!(v7)) {
Str t293 = S("null");
Str t295 = (v6.some ? v6.v : t293);
O_Json t296 = {true, t295};
R38 t297 = {.f_swapped = false, .f_current = t296};
return t297;
}
Mark t298 = *c->rg;
fn24(c, v0, v1, v6, v3);
region_reset(c->rg, &t298);
O_Json t299 = (O_Json){0};
R38 t300 = {.f_swapped = true, .f_current = t299};
return t300;
NEVER(R38);
}
// list
static L_Json fn30(Ctx *c, Str v0) {
(void)v0;
char t301 = fn20(c, v0);
if (UNLIKELY(c->err)) { L_Json x_ = {0}; return x_; }
(void)(t301);
Str t303g = v0; Table *t303 = group_at(&table0, t303g, false);
int64_t t302n; Entry **t302e = table_all(c, t303, &t302n); L_Json t302 = new_L_Json(c, t302n + 1); for (int64_t i = 0; i < t302n; i++) t302.p[i] = *(Str *)t302e[i]->value; t302.n = TAKEN(t302) = t302n;
return t302;
NEVER(L_Json);
}
// list_keys
static R41 fn31(Ctx *c, Str v0) {
(void)v0;
char t304 = fn20(c, v0);
if (UNLIKELY(c->err)) { R41 x_ = {0}; return x_; }
(void)(t304);
Str t306g = v0; Table *t306 = group_at(&table0, t306g, false);
int64_t t305n; Entry **t305e = table_all(c, t306, &t305n); L_Str t305 = new_L_Str(c, t305n + 1); for (int64_t i = 0; i < t305n; i++) t305.p[i] = t305e[i]->key; t305.n = TAKEN(t305) = t305n;
R41 t307 = {.f_keys = t305};
return t307;
NEVER(R41);
}
// list_groups
static R43 fn32(Ctx *c) {
int64_t t308n; Entry **t308e = table_all(c, &table0, &t308n); L_Str t308 = new_L_Str(c, t308n + 1); for (int64_t i = 0; i < t308n; i++) t308.p[i] = t308e[i]->key; t308.n = TAKEN(t308) = t308n;
L_Str t309 = t308; { char *at = alloc(c, size_L_Str(&t309)); move_L_Str(&t309, &at); }
L_Str v0 = t309; (void)v0;
Mark t310 = *c->rg;
t311env t311e = {0}; t311sort(c, v0.p, v0.n, &t311e);
region_reset(c->rg, &t310);
R43 t312 = {.f_groups = v0};
return t312;
NEVER(R43);
}
// scopes
static R46 fn33(Ctx *c) {
R43 t313 = fn32(c);
L_R45 t314 = new_L_R45(c, t313.f_groups.n + 1);
for (int64_t t315 = 0; t315 < t313.f_groups.n; t315++) {
Str v0 = t313.f_groups.p[t315]; (void)v0;
Str t317g = v0; Table *t317 = group_at(&table0, t317g, false);
int64_t t318 = ((int64_t)t317->n);
R45 t319 = {.f_name = v0, .f_keys = t318};
t314.p[t314.n] = t319; t314.n++; } TAKEN(t314) = t314.n;
R46 t320 = {.f_scopes = t314};
return t320;
NEVER(R46);
}
// entries
static R48 fn34(Ctx *c, Str v0, O_Str v1, O_Int v2, O_Str v3, O_L_Str v4, O_Bool v5) {
(void)v0;
(void)v1;
(void)v2;
(void)v3;
(void)v4;
(void)v5;
int64_t t321 = 100LL;
int64_t v6 = (v2.some ? v2.v : t321); (void)v6;
bool t323 = false;
bool v7 = (v5.some ? v5.v : t323); (void)v7;
char t325 = fn20(c, v0);
if (UNLIKELY(c->err)) { R48 x_ = {0}; return x_; }
(void)(t325);
L_Str t326 = new_L_Str(c, 1);
t326.n = TAKEN(t326) = 0;
L_Str v8 = (v4.some ? v4.v : t326); (void)v8;
if ((v8.n > 500LL)) {
E2 t329; t329.tag = 2; t329.u.v2.a0 = 500LL;
E2 *t329e = alloc(c, sizeof *t329e); *t329e = t329; c->err = 3; c->errv = t329e; { R48 x_ = {0}; return x_; }
}
int64_t t330 = now_ms();
int64_t v9 = i_mul(c, t330, 1000LL, 310); (void)v9;
Mark t331 = *c->rg;
O_Int t332; { int64_t *at = table_get((&table1), S("last")); t332.some = at != NULL; if (at) t332.v = *at; }
int64_t t333 = 0LL;
int64_t v10 = (t332.some ? t332.v : t333); (void)v10;
region_reset(c->rg, &t331);
bool t335 = (v9 > v10);
int64_t t336;
if (t335 == true) { 
t336 = v9;
goto L337;
}
if (t335 == false) { 
t336 = v10;
goto L337;
}
__builtin_unreachable();
L337:;
int64_t v11 = t336; (void)v11;
Mark t338 = *c->rg;
{ int64_t v = v11; int64_t *at = malloc((sizeof(v) + 7 & ~(size_t)7)); *at = v; table_set((&table1), S("last"), at); }
region_reset(c->rg, &t338);
bool t340 = (!v4.some);
L_Str t341;
if (t340 == true) { 
Str t343 = S("");
Str v12 = (v3.some ? v3.v : t343); (void)v12;
bool t345 = str_eq(v12, S(""));
L_Str t346;
if (t345 == true) { 
Str t349g = v0; Table *t349 = group_at(&table0, t349g, false);
int64_t t348n; Entry **t348e = table_all(c, t349, &t348n); L_Str t348 = new_L_Str(c, t348n + 1); for (int64_t i = 0; i < t348n; i++) t348.p[i] = t348e[i]->key; t348.n = TAKEN(t348) = t348n;
t346 = t348;
goto L347;
}
if (t345 == false) { 
Str t351g = v0; Table *t351 = group_at(&table0, t351g, false);
int64_t t350n; Entry **t350e = table_all(c, t351, &t350n); L_Str t350 = new_L_Str(c, t350n + 1); for (int64_t i = 0; i < t350n; i++) t350.p[i] = t350e[i]->key; t350.n = TAKEN(t350) = t350n;
L_Str t352 = new_L_Str(c, t350.n + 1);
for (int64_t t353 = 0; t353 < t350.n; t353++) {
Str v13 = t350.p[t353]; (void)v13;
if (str_starts(v13, v12)) { t352.p[t352.n] = t350.p[t353]; t352.n++; } } TAKEN(t352) = t352.n;
t346 = t352;
goto L347;
}
__builtin_unreachable();
L347:;
t341 = t346;
goto L342;
}
if (t340 == false) { 
L_Str t355 = new_L_Str(c, v8.n + 1);
for (int64_t t356 = 0; t356 < v8.n; t356++) {
Str v14 = v8.p[t356]; (void)v14;
Str t358g = v0; Table *t358 = group_at(&table0, t358g, false);
O_Json t357; { Str *at = table_get(t358, v14); t357.some = at != NULL; if (at) t357.v = *at; }
if (!((!t357.some))) { t355.p[t355.n] = v8.p[t356]; t355.n++; } } TAKEN(t355) = t355.n;
L_Str t359 = t355; { char *at = alloc(c, size_L_Str(&t359)); move_L_Str(&t359, &at); }
L_Str v15 = t359; (void)v15;
Mark t360 = *c->rg;
t361env t361e = {0}; t361sort(c, v15.p, v15.n, &t361e);
region_reset(c->rg, &t360);
t341 = v15;
goto L342;
}
__builtin_unreachable();
L342:;
L_Str v17 = t341; (void)v17;
bool t362 = !((!v4.some));
int64_t t363;
if (t362 == true) { 
t363 = 500LL;
goto L364;
}
if (t362 == false) { 
bool t365 = (v6 < 1LL);
int64_t t366;
if (t365 == true) { 
t366 = 1LL;
goto L367;
}
if (t365 == false) { 
bool t368 = (v6 > 500LL);
int64_t t369;
if (t368 == true) { 
t369 = 500LL;
goto L370;
}
if (t368 == false) { 
t369 = v6;
goto L370;
}
__builtin_unreachable();
L370:;
t366 = t369;
goto L367;
}
__builtin_unreachable();
L367:;
t363 = t366;
goto L364;
}
__builtin_unreachable();
L364:;
int64_t v18 = t363; (void)v18;
L_R3 t371 = new_L_R3(c, 1);
t371.n = TAKEN(t371) = 0;
L_R3 v19 = t371; (void)v19;
int64_t v20 = 0LL; (void)v20;
bool v21 = false; (void)v21;
for (int64_t t373 = 0LL, t374 = v17.n; t373 < t374; t373++) { int64_t v22 = t373; (void)v22;

int64_t t375;
if (v7 == true) { 
t375 = ((v17.n - 1LL) - v22);
goto L376;
}
if (v7 == false) { 
t375 = v22;
goto L376;
}
__builtin_unreachable();
L376:;
Str v23 = v17.p[idx(c, t375, v17.n, 329)]; (void)v23;
if ((((!((!v4.some)) && (v22 > 0LL)) && (v19.n > 0LL)) && str_eq(v19.p[idx(c, (v19.n - 1LL), v19.n, 330)].f_key, v23))) {
continue;
}
bool t380;
if (v1.some) { Str v24 = v1.v; (void)v24; 
bool t382;
if (v7 == true) { 
t382 = (str_cmp(v23, v24) >= 0);
goto L383;
}
if (v7 == false) { 
t382 = (str_cmp(v23, v24) <= 0);
goto L383;
}
__builtin_unreachable();
L383:;
t380 = t382;
goto L381;
}
if (!v1.some) { 
t380 = false;
goto L381;
}
__builtin_unreachable();
L381:;
if (t380) {
continue;
}
Str t385g = v0; Table *t385 = group_at(&table0, t385g, false);
O_Json t384; { Str *at = table_get(t385, v23); t384.some = at != NULL; if (at) t384.v = *at; }
Str t386 = S("null");
Str v25 = (t384.some ? t384.v : t386); (void)v25;
int64_t v26 = v25.n; (void)v26;
int64_t t389 = v20;
int64_t t391 = (18LL + v23.n);
bool t392 = (v26 > 8000000LL);
int64_t t393;
if (t392 == true) { 
t393 = 0LL;
goto L394;
}
if (t392 == false) { 
t393 = v26;
goto L394;
}
__builtin_unreachable();
L394:;
v20 = i_add(c, t389, i_add(c, t391, t393, 334), 334);
if (((v19.n == v18) || ((v19.n > 0LL) && (v20 > 1000000LL)))) {
v21 = true;
break;
}
bool t397 = (v26 > 8000000LL);
R3 t398;
if (t397 == true) { 
O_Int t400 = {true, v26};
R3 t401 = {.f_key = v23, .f_value = S("null"), .f_omitted_5f_bytes = t400};
t398 = t401;
goto L399;
}
if (t397 == false) { 
O_Int t402 = (O_Int){0};
R3 t403 = {.f_key = v23, .f_value = v25, .f_omitted_5f_bytes = t402};
t398 = t403;
goto L399;
}
__builtin_unreachable();
L399:;
push_L_R3(c, &v19, t398);
}
L_R3 t404 = v19;
O_Str t405;
if (v21 == true) { 
Str t408 = v19.p[idx(c, (v19.n - 1LL), v19.n, 341)].f_key;
O_Str t409 = {true, t408};
t405 = t409;
goto L406;
}
if (v21 == false) { 
t405 = (O_Str){0};
goto L406;
}
__builtin_unreachable();
L406:;
O_Str t410 = t405;
bool t411 = (!v4.some);
int64_t t412;
if (t411 == true) { 
t412 = v17.n;
goto L413;
}
if (t411 == false) { 
Str t416g = v0; Table *t416 = group_at(&table0, t416g, false);
t412 = ((int64_t)t416->n);
goto L413;
}
__builtin_unreachable();
L413:;
R48 t417 = {.f_entries = t404, .f_next_5f_cursor = t410, .f_total = t412, .f_order = v11};
return t417;
NEVER(R48);
}

static void run19(Ctx *c, Str data, Buf *out) {
  R26 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R26(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R25 r = fn19(c, a.f_type, a.f_event_5f_type, a.f_scope, a.f_key, a.f_old_5f_value, a.f_new_5f_value, a.f_order); if (LIKELY(!c->err)) { out->n = 0; enc_R25(out, &r); }
}
static void run25(Ctx *c, Str data, Buf *out) {
  R33 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R33(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R32 r = fn25(c, a.f_scope, a.f_key, a.f_value); if (LIKELY(!c->err)) { out->n = 0; enc_R32(out, &r); }
}
static void run26(Ctx *c, Str data, Buf *out) {
  R34 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R34(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  O_Json r = fn26(c, a.f_scope, a.f_key); if (LIKELY(!c->err)) { out->n = 0; enc_O_Json(out, &r); }
}
static void run27(Ctx *c, Str data, Buf *out) {
  R35 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R35(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  O_Json r = fn27(c, a.f_scope, a.f_key); if (LIKELY(!c->err)) { out->n = 0; enc_O_Json(out, &r); }
}
static void run28(Ctx *c, Str data, Buf *out) {
  R37 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R37(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R36 r = fn28(c, a.f_scope, a.f_key, a.f_ops); if (LIKELY(!c->err)) { out->n = 0; enc_R36(out, &r); }
}
static void run29(Ctx *c, Str data, Buf *out) {
  R39 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R39(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R38 r = fn29(c, a.f_scope, a.f_key, a.f_expected, a.f_value, a.f_create); if (LIKELY(!c->err)) { out->n = 0; enc_R38(out, &r); }
}
static void run30(Ctx *c, Str data, Buf *out) {
  R40 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R40(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  L_Json r = fn30(c, a.f_scope); if (LIKELY(!c->err)) { out->n = 0; enc_L_Json(out, &r); }
}
static void run31(Ctx *c, Str data, Buf *out) {
  R42 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R42(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R41 r = fn31(c, a.f_scope); if (LIKELY(!c->err)) { out->n = 0; enc_R41(out, &r); }
}
static void run32(Ctx *c, Str data, Buf *out) {
  (void)data;
  R43 r = fn32(c); if (LIKELY(!c->err)) { out->n = 0; enc_R43(out, &r); }
}
static void run33(Ctx *c, Str data, Buf *out) {
  (void)data;
  R46 r = fn33(c); if (LIKELY(!c->err)) { out->n = 0; enc_R46(out, &r); }
}
static void run34(Ctx *c, Str data, Buf *out) {
  R49 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R49(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R48 r = fn34(c, a.f_scope, a.f_cursor, a.f_limit, a.f_prefix, a.f_keys, a.f_reverse); if (LIKELY(!c->err)) { out->n = 0; enc_R48(out, &r); }
}
enum { start_none };
enum { stop_none };
static bool load0(Ctx *c, Str key, Str text) { Str v; In in = {text.p, text.p + text.n, c->rg, NULL, 0}; if (!dec_Json(&in, &v)) return false; Str *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_Json(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_Json(at, &rest); char *cut = memchr(key.p, 0, (size_t)key.n); if (!cut) return false; table_set(group_at(&table0, (Str){key.p, cut - key.p}, true), (Str){cut + 1, key.p + key.n - cut - 1}, at); return true; }
static void load_(Ctx *c) {
  table_open(c, &table0, env_or("STATE_FILE", "/tmp/state2/state.log"), load0);
}

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 2: { const E1 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"because\",\"message\":\"Because\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"code\":"); enc_Str(b, &(*v).u.v0.a0); put_lit(b, ",\"message\":"); enc_Str(b, &(*v).u.v0.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  case 3: { const E2 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"RESERVED_SCOPE\",\"message\":\"ReservedScope\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"scope\":"); enc_Str(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"TOO_DEEP\",\"message\":\"TooDeep\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"depth\":"); enc_Int(b, &(*v).u.v1.a0); put_lit(b, ",\"most\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
    case 2: { put_lit(b, ",\"error\":{\"code\":\"INVALID_KEYS\",\"message\":\"InvalidKeys\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"most\":"); enc_Int(b, &(*v).u.v2.a0); put_c(b, '}'); put_c(b, '}'); break; }
    case 3: { put_lit(b, ",\"error\":{\"code\":\"INVALID_INPUT\",\"message\":\"InvalidInput\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"why\":"); enc_Str(b, &(*v).u.v3.a0); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"state2::on-changed", "{\"type\":\"registerfunction\",\"id\":\"state2::on-changed\",\"description\":\"Told after each change that was made\",\"request_format\":{\"type\":\"object\",\"properties\":{\"type\":{\"type\":\"string\"},\"event_type\":{\"title\":\"Change\",\"type\":\"string\",\"enum\":[\"state:created\",\"state:updated\",\"state:deleted\"]},\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"},\"old_value\":{},\"new_value\":{},\"order\":{\"type\":\"integer\"}},\"required\":[\"type\",\"event_type\",\"scope\",\"key\",\"new_value\",\"order\"],\"title\":\"on_changed input\",\"x-iii-args\":[\"type\",\"event_type\",\"scope\",\"key\",\"old_value\",\"new_value\",\"order\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"type\":{\"type\":\"string\"},\"event_type\":{\"title\":\"Change\",\"type\":\"string\",\"enum\":[\"state:created\",\"state:updated\",\"state:deleted\"]},\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"},\"old_value\":{},\"new_value\":{},\"order\":{\"type\":\"integer\"}},\"required\":[\"type\",\"event_type\",\"scope\",\"key\",\"new_value\",\"order\"]},\"effects\":{\"list\":[],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"private\":true}", run19, false, true, true, NULL},
  {"state2::set", "{\"type\":\"registerfunction\",\"id\":\"state2::set\",\"description\":\"Store a value at a key in a state scope\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"},\"value\":{}},\"required\":[\"scope\",\"key\",\"value\"],\"title\":\"set input\",\"x-iii-args\":[\"scope\",\"key\",\"value\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"old_value\":{},\"new_value\":{}},\"required\":[\"new_value\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"state2::on-changed\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run25, false, false, false, NULL},
  {"state2::get", "{\"type\":\"registerfunction\",\"id\":\"state2::get\",\"description\":\"Read the value stored at a key in a state scope\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"}},\"required\":[\"scope\",\"key\"],\"title\":\"get input\",\"x-iii-args\":[\"scope\",\"key\"]},\"response_format\":{\"anyOf\":[{},{\"type\":\"null\"}]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run26, false, false, false, NULL},
  {"state2::delete", "{\"type\":\"registerfunction\",\"id\":\"state2::delete\",\"description\":\"Delete the value stored at a key in a state scope\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"}},\"required\":[\"scope\",\"key\"],\"title\":\"delete input\",\"x-iii-args\":[\"scope\",\"key\"]},\"response_format\":{\"anyOf\":[{},{\"type\":\"null\"}]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"delete\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"state2::on-changed\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run27, false, false, false, NULL},
  {"state2::update", "{\"type\":\"registerfunction\",\"id\":\"state2::update\",\"description\":\"Update part of a stored value: set, merge, increment, append or remove fields\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"},\"ops\":{\"type\":\"array\",\"items\":{\"title\":\"Op\",\"oneOf\":[{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"value\":{},\"type\":{\"type\":\"string\",\"const\":\"set\"}},\"required\":[\"type\",\"path\"]},{\"type\":\"object\",\"properties\":{\"path\":{},\"value\":{},\"type\":{\"type\":\"string\",\"const\":\"merge\"}},\"required\":[\"type\",\"value\"]},{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"by\":{\"type\":\"integer\"},\"type\":{\"type\":\"string\",\"const\":\"increment\"}},\"required\":[\"type\",\"path\",\"by\"]},{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"by\":{\"type\":\"integer\"},\"type\":{\"type\":\"string\",\"const\":\"decrement\"}},\"required\":[\"type\",\"path\",\"by\"]},{\"type\":\"object\",\"properties\":{\"path\":{},\"value\":{},\"type\":{\"type\":\"string\",\"const\":\"append\"}},\"required\":[\"type\",\"value\"]},{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"type\":{\"type\":\"string\",\"const\":\"remove\"}},\"required\":[\"type\",\"path\"]}]}}},\"required\":[\"scope\",\"key\",\"ops\"],\"title\":\"update input\",\"x-iii-args\":[\"scope\",\"key\",\"ops\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"old_value\":{},\"new_value\":{},\"errors\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"op_index\":{\"type\":\"integer\"},\"code\":{\"type\":\"string\"},\"message\":{\"type\":\"string\"},\"doc_url\":{\"type\":\"string\"}},\"required\":[\"op_index\",\"code\",\"message\",\"doc_url\"],\"title\":\"Refusal\"}}},\"required\":[\"new_value\",\"errors\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"state2::on-changed\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run28, false, false, false, NULL},
  {"state2::compare-and-set", "{\"type\":\"registerfunction\",\"id\":\"state2::compare-and-set\",\"description\":\"Set a value only if it equals `expected` now, or is not there when there is no `expected`\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"key\":{\"type\":\"string\"},\"expected\":{},\"value\":{},\"create\":{\"type\":\"boolean\",\"description\":\"false when it is left out\"}},\"required\":[\"scope\",\"key\",\"value\"],\"title\":\"compare_and_set input\",\"x-iii-args\":[\"scope\",\"key\",\"expected\",\"value\",\"create\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"swapped\":{\"type\":\"boolean\"},\"current\":{}},\"required\":[\"swapped\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"state2::on-changed\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run29, false, false, false, NULL},
  {"state2::list", "{\"type\":\"registerfunction\",\"id\":\"state2::list\",\"description\":\"List every value stored in a state scope\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"],\"title\":\"list input\",\"x-iii-args\":[\"scope\"]},\"response_format\":{\"type\":\"array\",\"items\":{}},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run30, false, false, false, NULL},
  {"state2::list_keys", "{\"type\":\"registerfunction\",\"id\":\"state2::list_keys\",\"description\":\"List the keys stored in a state scope\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"],\"title\":\"list_keys input\",\"x-iii-args\":[\"scope\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"keys\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"keys\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run31, false, false, false, NULL},
  {"state2::list_groups", "{\"type\":\"registerfunction\",\"id\":\"state2::list_groups\",\"description\":\"List all state scopes (groups) that hold values\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"list_groups input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"groups\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}},\"required\":[\"groups\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run32, false, false, false, NULL},
  {"state2::scopes", "{\"type\":\"registerfunction\",\"id\":\"state2::scopes\",\"description\":\"List every state scope with how many keys it holds, in one call\",\"request_format\":{\"type\":\"object\",\"properties\":{},\"required\":[],\"title\":\"scopes input\",\"x-iii-args\":[]},\"response_format\":{\"type\":\"object\",\"properties\":{\"scopes\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"},\"keys\":{\"type\":\"integer\"}},\"required\":[\"name\",\"keys\"]}}},\"required\":[\"scopes\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run33, false, false, false, NULL},
  {"state2::entries", "{\"type\":\"registerfunction\",\"id\":\"state2::entries\",\"description\":\"Read the keys of a state scope with their values, one page at a time in key order\",\"request_format\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"},\"cursor\":{\"type\":\"string\"},\"limit\":{\"type\":\"integer\",\"description\":\"100 when it is left out\"},\"prefix\":{\"type\":\"string\"},\"keys\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"reverse\":{\"type\":\"boolean\",\"description\":\"false when it is left out\"}},\"required\":[\"scope\"],\"title\":\"entries input\",\"x-iii-args\":[\"scope\",\"cursor\",\"limit\",\"prefix\",\"keys\",\"reverse\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"entries\":{\"type\":\"array\",\"items\":{\"type\":\"object\",\"properties\":{\"key\":{\"type\":\"string\"},\"value\":{},\"omitted_bytes\":{\"type\":\"integer\"}},\"required\":[\"key\",\"value\"],\"title\":\"Entry\"}},\"next_cursor\":{\"type\":\"string\"},\"total\":{\"type\":\"integer\"},\"order\":{\"type\":\"integer\"}},\"required\":[\"entries\",\"total\",\"order\"]},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"state2:Order\",\"place\":{\"memory\":\"Order\"},\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"state2:State\",\"place\":{\"env\":\"STATE_FILE\",\"default\":\"/tmp/state2/state.log\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"RESERVED_SCOPE\",\"payload\":{\"type\":\"object\",\"properties\":{\"scope\":{\"type\":\"string\"}},\"required\":[\"scope\"]}},{\"code\":\"TOO_DEEP\",\"payload\":{\"type\":\"object\",\"properties\":{\"depth\":{\"type\":\"integer\"},\"most\":{\"type\":\"integer\"}},\"required\":[\"depth\",\"most\"]}},{\"code\":\"INVALID_KEYS\",\"payload\":{\"type\":\"object\",\"properties\":{\"most\":{\"type\":\"integer\"}},\"required\":[\"most\"]}},{\"code\":\"INVALID_INPUT\",\"payload\":{\"type\":\"object\",\"properties\":{\"why\":{\"type\":\"string\"}},\"required\":[\"why\"]}}]}}", run34, false, false, false, NULL},
};
static const Observer observers[] = {
  {0},
};
const Part part_state2 = {"state2", functions, 11, observers, 0, write_error, load_, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_state2};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
