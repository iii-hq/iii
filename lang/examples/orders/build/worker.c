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
struct R1 { Str f_id; Str f_sku; int64_t f_qty; double f_total; int64_t f_at; };
typedef struct { bool some; Str v; } O_Str;
typedef struct R3 R3;
struct R3 { Str f_sku; int64_t f_count; double f_price; };
typedef struct R2 R2;
struct R2 { Str f_sku; int64_t f_qty; };
typedef struct E1 E1;
struct E1 { int32_t tag; union { char none; struct { Str a0; } v0; struct { Str a0; int64_t a1; } v1; } u; };
typedef struct R8 R8;
struct R8 { double f_total; double f_discount; int64_t f_lines; };
typedef struct R6 R6;
struct R6 { Str f_sku; double f_price; int64_t f_qty; };
typedef struct R6 R6;
typedef struct { R6 *p; int64_t n, cap; } L_R6;
typedef struct R7 R7;
struct R7 { L_R6 f_lines; O_Str f_coupon; };
typedef struct E2 E2;
struct E2 { int32_t tag; union { char none; struct { Str a0; int64_t a1; } v1; } u; };
typedef struct { bool some; R1 v; } O_R1;
typedef struct R11 R11;
struct R11 { Str f_sku; int64_t f_qty; O_Str f_coupon; };
typedef struct R0 R0;
struct R0 { Str f_code; Str f_message; };
typedef struct R12 R12;
struct R12 { Str f_id; };
typedef struct R13 R13;
struct R13 { Str f_sku; int64_t f_qty; };
static void enc_R2(Buf *b, const R2 *v);
static void enc_Str(Buf *b, const Str *v);
static void enc_Str(Buf *b, const Str *v) { put_str(b, *v); }
static void enc_Int(Buf *b, const int64_t *v);
static void enc_Int(Buf *b, const int64_t *v) { put_int(b, (int64_t)*v); }
static void enc_R2(Buf *b, const R2 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_c(b, '}'); }
static bool dec_Str(In *in, Str *v);
static bool dec_Str(In *in, Str *v) { return get_str(in, v); }
static bool dec_Int(In *in, int64_t *v);
static bool dec_Int(In *in, int64_t *v) { return get_int(in, v); }
static COLD bool error_1_0_1(Ctx *c, Reply r, E1 *v) { In in_ = {r.details.p, r.details.p + r.details.n, c->rg, NULL, 0}, *in = &in_; (void)in;
  if (str_eq(r.code, S("unknown_sku"))) { v->tag = 0; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->u.v0.a0)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); return true; }
  if (str_eq(r.code, S("out_of_stock"))) { v->tag = 1; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->u.v1.a0)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    case 4: if (!memcmp(k.p, "left", 4)) { if (!dec_Int(in, &v->u.v1.a1)) return bad(in, "`left`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`left` is missing"); return true; }
  return false;
}
static bool dec_R3(In *in, R3 *v);
static bool dec_N0(In *in, Str *v);
static bool dec_N0(In *in, Str *v) { return dec_Str(in, v); }
static bool dec_Float(In *in, double *v);
static bool dec_Float(In *in, double *v) { return get_float(in, v); }
static bool dec_R3(In *in, R3 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_N0(in, &v->f_sku)) return bad(in, "`sku`: a value of the type Sku is needed"); seen |= 1ull << 0; continue; } break;
    case 5: if (!memcmp(k.p, "count", 5)) { if (!dec_Int(in, &v->f_count)) return bad(in, "`count`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "price", 5)) { if (!dec_Float(in, &v->f_price)) return bad(in, "`price`: a value of the type Float is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`count` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`price` is missing"); return true; }
static inline L_R6 new_L_R6(Ctx *c, int64_t cap) { int64_t *h = alloc(c, 8 + (size_t)cap * sizeof(R6)); *h = 0; return (L_R6){(R6 *)(h + 1), 0, cap}; }
static inline void push_L_R6(Ctx *c, L_R6 *l, R6 v) {
  if (UNLIKELY(l->n == l->cap || TAKEN(*l) != l->n)) { L_R6 m = new_L_R6(c, l->n < 4 ? 8 : (size_t)l->n * sizeof(R6) < 1 << 19 ? l->n * 2 : l->n * 64); if (l->n) memcpy(m.p, l->p, (size_t)l->n * sizeof(R6)); m.n = l->n; *l = m; }
  l->p[l->n++] = v; TAKEN(*l) = l->n;
}
static void enc_R7(Buf *b, const R7 *v);
static void enc_L_R6(Buf *b, const L_R6 *v);
static void enc_R6(Buf *b, const R6 *v);
static void enc_Float(Buf *b, const double *v);
static void enc_Float(Buf *b, const double *v) { put_float(b, *v); }
static void enc_R6(Buf *b, const R6 *v) {  put_lit(b, "{\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"price\":"); enc_Float(b, &v->f_price); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_c(b, '}'); }
static void enc_L_R6(Buf *b, const L_R6 *v) { put_c(b, '['); for (int64_t i = 0; i < v->n; i++) { if (i) put_c(b, ','); enc_R6(b, &v->p[i]); } put_c(b, ']'); }
static void enc_R7(Buf *b, const R7 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"lines\":"); enc_L_R6(b, &v->f_lines); if (v->f_coupon.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"coupon\":"); enc_Str(b, &v->f_coupon.v); } put_c(b, '}'); }
static COLD bool error_2_0_1(Ctx *c, Reply r, E2 *v) { In in_ = {r.details.p, r.details.p + r.details.n, c->rg, NULL, 0}, *in = &in_; (void)in;
  if (str_eq(r.code, S("empty_basket"))) { v->tag = 0;  return true; }
  if (str_eq(r.code, S("bad_quantity"))) { v->tag = 1; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->u.v1.a0)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_Int(in, &v->u.v1.a1)) return bad(in, "`qty`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`qty` is missing"); return true; }
  return false;
}
static bool dec_R8(In *in, R8 *v);
static bool dec_R8(In *in, R8 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Float(in, &v->f_total)) return bad(in, "`total`: a value of the type Float is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "lines", 5)) { if (!dec_Int(in, &v->f_lines)) return bad(in, "`lines`: a value of the type Int is needed"); seen |= 1ull << 2; continue; } break;
    case 8: if (!memcmp(k.p, "discount", 8)) { if (!dec_Float(in, &v->f_discount)) return bad(in, "`discount`: a value of the type Float is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`total` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`discount` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`lines` is missing"); return true; }
static size_t size_R1(const R1 *v); static void move_R1(R1 *v, char **at);
static size_t size_Str(const Str *v); static void move_Str(Str *v, char **at);
static size_t size_Str(const Str *v) { size_t s = 0; (void)v; s = ((size_t)v->n + 7) & ~(size_t)7; return s; }
static void move_Str(Str *v, char **at) { (void)v; (void)at; memcpy(*at, v->p, (size_t)v->n); v->p = *at; *at += ((size_t)v->n + 7) & ~(size_t)7; }
static size_t size_R1(const R1 *v) { size_t s = 0; (void)v; s += size_Str(&v->f_id); s += size_Str(&v->f_sku); return s; }
static void move_R1(R1 *v, char **at) { (void)v; (void)at; move_Str(&v->f_id, at); move_Str(&v->f_sku, at); }
static void enc_R11(Buf *b, const R11 *v);
static void enc_R11(Buf *b, const R11 *v) { bool more = false; put_c(b, '{'); if (more) put_c(b, ','); more = true; put_lit(b, "\"sku\":"); enc_Str(b, &v->f_sku); if (more) put_c(b, ','); more = true; put_lit(b, "\"qty\":"); enc_Int(b, &v->f_qty); if (v->f_coupon.some) { if (more) put_c(b, ','); more = true; put_lit(b, "\"coupon\":"); enc_Str(b, &v->f_coupon.v); } put_c(b, '}'); }
static bool dec_R1(In *in, R1 *v);
static bool dec_R1(In *in, R1 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "at", 2)) { if (!dec_Int(in, &v->f_at)) return bad(in, "`at`: a value of the type Int is needed"); seen |= 1ull << 4; continue; } break;
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 1; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_Int(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Int is needed"); seen |= 1ull << 2; continue; } break;
    case 5: if (!memcmp(k.p, "total", 5)) { if (!dec_Float(in, &v->f_total)) return bad(in, "`total`: a value of the type Float is needed"); seen |= 1ull << 3; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 2 & 1)) return bad(in, "`qty` is missing"); if (!(seen >> 3 & 1)) return bad(in, "`total` is missing"); if (!(seen >> 4 & 1)) return bad(in, "`at` is missing"); return true; }
static void enc_R1(Buf *b, const R1 *v);
static void enc_R1(Buf *b, const R1 *v) {  put_lit(b, "{\"id\":"); enc_Str(b, &v->f_id); put_lit(b, ",\"sku\":"); enc_Str(b, &v->f_sku); put_lit(b, ",\"qty\":"); enc_Int(b, &v->f_qty); put_lit(b, ",\"total\":"); enc_Float(b, &v->f_total); put_lit(b, ",\"at\":"); enc_Int(b, &v->f_at); put_c(b, '}'); }
static bool dec_R11(In *in, R11 *v);
static bool dec_O_Str(In *in, O_Str *v);
static bool dec_O_Str(In *in, O_Str *v) { if (get_null(in)) { v->some = false; return true; } v->some = true; return dec_Str(in, &v->v); }
static bool dec_R11(In *in, R11 *v) { v->f_coupon.some = false; uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_Int(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    case 6: if (!memcmp(k.p, "coupon", 6)) { if (!dec_O_Str(in, &v->f_coupon)) return bad(in, "`coupon`: a value of the type Option<String> is needed"); seen |= 1ull << 2; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`qty` is missing"); return true; }
static bool dec_R12(In *in, R12 *v);
static bool dec_R12(In *in, R12 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 2: if (!memcmp(k.p, "id", 2)) { if (!dec_Str(in, &v->f_id)) return bad(in, "`id`: a value of the type String is needed"); seen |= 1ull << 0; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`id` is missing"); return true; }
static void enc_O_R1(Buf *b, const O_R1 *v);
static void enc_O_R1(Buf *b, const O_R1 *v) { if (v->some) enc_R1(b, &v->v); else put_lit(b, "null"); }
static bool dec_R13(In *in, R13 *v);
static bool dec_R13(In *in, R13 *v) { uint64_t seen = 0; if (!take(in, '{')) return bad(in, "an object is needed");
  if (!take(in, '}')) { do { Str k; if (!get_str(in, &k) || !take(in, ':')) return bad(in, "a key is needed"); switch (k.n) {
    case 3: if (!memcmp(k.p, "sku", 3)) { if (!dec_Str(in, &v->f_sku)) return bad(in, "`sku`: a value of the type String is needed"); seen |= 1ull << 0; continue; } if (!memcmp(k.p, "qty", 3)) { if (!dec_Int(in, &v->f_qty)) return bad(in, "`qty`: a value of the type Int is needed"); seen |= 1ull << 1; continue; } break;
    } if (!get_skip(in, NULL)) return bad(in, "this is not JSON"); } while (take(in, ',')); if (!take(in, '}')) return bad(in, "an object does not end"); }
  if (!(seen >> 0 & 1)) return bad(in, "`sku` is missing"); if (!(seen >> 1 & 1)) return bad(in, "`qty` is missing"); return true; }
static void enc_Unit(Buf *b, const char *v);
static void enc_Unit(Buf *b, const char *v) { (void)v; put_lit(b, "null"); }
static Table table0; // Orders
static inline Str folder1(void) { return env_or("ORDERS_DIR", "/tmp/iii-orders"); }
static R1 fn0(Ctx *c, Str v0, int64_t v1, O_Str v2);
static O_R1 fn1(Ctx *c, Str v0);
static Str fn2(Ctx *c, Str v0, int64_t v1);
static char fn3(Ctx *c, const R1 *v0);

// place
static R1 fn0(Ctx *c, Str v0, int64_t v1, O_Str v2) {
(void)v0;
(void)v1;
(void)v2;
R2 t1 = {.f_sku = v0, .f_qty = v1};
Pending t2; { size_t t3 = call_begin(c, S("stock::reserve"), &t2);
enc_R2(&tx, &t1);
call_end(t3); }
Reply t4 = call_wait(c, t2);
if (UNLIKELY(!t4.ok)) {
E1 *x = alloc(c, sizeof *x); if (error_1_0_1(c, t4, x)) { c->err = 2; c->errv = x; { R1 x_ = {0}; return x_; } }
reply_fail(c, t4); }
R3 t5; { In in = {t4.value.p, t4.value.p + t4.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R3(&in, &t5))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R3 v3 = t5; (void)v3;
R6 t6 = {.f_sku = v0, .f_price = v3.f_price, .f_qty = v1};
L_R6 t7 = new_L_R6(c, 1);
t7.p[0] = t6;
t7.n = TAKEN(t7) = 1;
R7 t8 = {.f_lines = t7, .f_coupon = v2};
Pending t9; { size_t t10 = call_begin(c, S("pricing::quote"), &t9);
enc_R7(&tx, &t8);
call_end(t10); }
Reply t11 = call_wait(c, t9);
if (UNLIKELY(!t11.ok)) {
E2 *x = alloc(c, sizeof *x); if (error_2_0_1(c, t11, x)) { c->err = 3; c->errv = x; { R1 x_ = {0}; return x_; } }
reply_fail(c, t11); }
R8 t12; { In in = {t11.value.p, t11.value.p + t11.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R8(&in, &t12))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
R8 v4 = t12; (void)v4;
Str t13 = uuid_text(c);
int64_t t14 = now_ms();
R1 t15 = {.f_id = t13, .f_sku = v0, .f_qty = v1, .f_total = v4.f_total, .f_at = t14};
R1 v5 = t15; (void)v5;
Mark t16 = *c->rg;
{ R1 v = v5; R1 *at = malloc((sizeof(v) + 7 & ~(size_t)7) + size_R1(&v)); *at = v; char *rest = (char *)at + ((sizeof(v) + 7) & ~(size_t)7); move_R1(at, &rest); table_set((&table0), v5.f_id, at); }
region_reset(c->rg, &t16);
return v5;
NEVER(R1);
}
// get
static O_R1 fn1(Ctx *c, Str v0) {
(void)v0;
O_R1 t18; { R1 *at = table_get((&table0), v0); t18.some = at != NULL; if (at) t18.v = *at; }
return t18;
NEVER(O_R1);
}
// try_place
static Str fn2(Ctx *c, Str v0, int64_t v1) {
(void)v0;
(void)v1;
O_Str t19 = (O_Str){0};
R11 t20 = {.f_sku = v0, .f_qty = v1, .f_coupon = t19};
Pending t21; { size_t t22 = call_begin(c, S("orders::place"), &t21);
enc_R11(&tx, &t20);
call_end(t22); }
Reply t23 = call_wait(c, t21);
R1 t24; memset(&t24, 0, sizeof t24); if (t23.ok) {
R1 t25; { In in = {t23.value.p, t23.value.p + t23.value.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R1(&in, &t25))) iii_fail(c, S("invalid_response"), S("the answer does not have the type that its worker says")); }
t24 = t25;
}
Str t26;
if (t23.ok) { R1 v2 = t24; (void)v2; 
scratch.n = 0;
put_lit(&scratch, "order of ");
enc_Int(&scratch, &v2.f_qty);
put_lit(&scratch, " for ");
enc_Float(&scratch, &v2.f_total);
Str t28 = str_of_buf(c, scratch.p, scratch.n);
t26 = t28;
goto L27;
}
E1 t29; t29.tag = -1; if (!t23.ok && !error_1_0_1(c, t23, &t29)) t29.tag = -1;
if (!t23.ok && t29.tag == 1 && t29.tag == 1) { int64_t v3 = t29.u.v1.a1; (void)v3; 
scratch.n = 0;
put_lit(&scratch, "only ");
enc_Int(&scratch, &v3);
put_lit(&scratch, " left");
Str t30 = str_of_buf(c, scratch.p, scratch.n);
t26 = t30;
goto L27;
}
E1 t31; t31.tag = -1; if (!t23.ok && !error_1_0_1(c, t23, &t31)) t31.tag = -1;
if (!t23.ok && t31.tag == 0 && t31.tag == 0) { Str v4 = t31.u.v0.a0; (void)v4; 
scratch.n = 0;
put_lit(&scratch, "we do not have ");
put_raw(&scratch, v4.p, (size_t)v4.n);
Str t32 = str_of_buf(c, scratch.p, scratch.n);
t26 = t32;
goto L27;
}
if (!(t23.ok)) { R0 v5 = {t23.code, t23.msg}; (void)v5;
scratch.n = 0;
put_lit(&scratch, "failed: ");
put_raw(&scratch, v5.f_code.p, (size_t)v5.f_code.n);
Str t33 = str_of_buf(c, scratch.p, scratch.n);
t26 = t33;
goto L27;
}
reply_fail(c, t23);
L27:;
return t26;
NEVER(Str);
}
// observer-1
static char fn3(Ctx *c, const R1 *v0) {
(void)v0;
Mark t34 = *c->rg;
R1 t35 = (*v0); scratch.n = 0; enc_R1(&scratch, &t35); folder_set(c, folder1(), (*v0).f_id, (Str){scratch.p, (int64_t)scratch.n});
region_reset(c->rg, &t34);
return 0;
}

static void run0(Ctx *c, Str data, Buf *out) {
  R11 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R11(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  R1 r = fn0(c, a.f_sku, a.f_qty, a.f_coupon); if (LIKELY(!c->err)) { out->n = 0; enc_R1(out, &r); }
}
static void run1(Ctx *c, Str data, Buf *out) {
  R12 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R12(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  O_R1 r = fn1(c, a.f_id); if (LIKELY(!c->err)) { out->n = 0; enc_O_R1(out, &r); }
}
static void run2(Ctx *c, Str data, Buf *out) {
  R13 a; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (UNLIKELY(!dec_R13(&in, &a))) { const char *w = in.why ? in.why : "this is not JSON"; iii_fail(c, S("invalid_input"), (Str){w, (int64_t)strlen(w)}); }
  Str r = fn2(c, a.f_sku, a.f_qty); if (LIKELY(!c->err)) { out->n = 0; enc_Str(out, &r); }
}
static void run3(Ctx *c, Str data, Buf *out) {
  R1 a; bool have = false; Str k; In in = {data.p, data.p + data.n, c->rg, NULL, 0}; if (!have && take(&in, '{')) do { if (!get_str(&in, &k) || !take(&in, ':')) break; if (str_eq(k, S("output"))) { have = dec_R1(&in, &a); break; } if (!get_skip(&in, NULL)) break; } while (take(&in, ','));
  if (!have && !str_has(data, S("\"activation_id\":"))) { in = (In){data.p, data.p + data.n, c->rg, NULL, 0}; have = dec_R1(&in, &a); }
  if (!have) iii_fail(c, S("invalid_input"), S("what is observed does not have the type that this observer takes"));
  char r = fn3(c, &a); if (LIKELY(!c->err)) { out->n = 0; enc_Unit(out, &r); }
}
enum { start_none };
enum { stop_none };

static void write_error(Ctx *c, Buf *b) {
  switch (c->err) {
  case 2: { const E1 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"unknown_sku\",\"message\":\"UnknownSku\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v0.a0); put_c(b, '}'); put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"out_of_stock\",\"message\":\"OutOfStock\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v1.a0); put_lit(b, ",\"left\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  case 3: { const E2 *v = c->errv; switch (v->tag) {
    case 0: { put_lit(b, ",\"error\":{\"code\":\"empty_basket\",\"message\":\"EmptyBasket\"");  put_c(b, '}'); break; }
    case 1: { put_lit(b, ",\"error\":{\"code\":\"bad_quantity\",\"message\":\"BadQuantity\""); put_lit(b, ",\"details\":");  put_lit(b, "{\"sku\":"); enc_Str(b, &(*v).u.v1.a0); put_lit(b, ",\"qty\":"); enc_Int(b, &(*v).u.v1.a1); put_c(b, '}'); put_c(b, '}'); break; }
  } break; }
  }
}

static const Function functions[] = {
  {"orders::place", "{\"type\":\"registerfunction\",\"id\":\"orders::place\",\"description\":\"Reserve the item, price it, keep the order\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"},\"coupon\":{\"type\":\"string\"}},\"required\":[\"sku\",\"qty\"],\"title\":\"place input\",\"x-iii-args\":[\"sku\",\"qty\",\"coupon\"]},\"response_format\":{\"type\":\"object\",\"properties\":{\"id\":{\"type\":\"string\"},\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"},\"total\":{\"type\":\"number\"},\"at\":{\"type\":\"integer\"}},\"required\":[\"id\",\"sku\",\"qty\",\"total\",\"at\"],\"title\":\"Order\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"stock::reserve\",\"evidence\":\"in code\"},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"stock::reserve\",\"grade\":\"confirmed\"}},{\"kind\":\"call\",\"function\":\"pricing::quote\",\"evidence\":\"in code\"},{\"kind\":\"write\",\"name\":\"orders:Orders\",\"place\":{\"memory\":\"Orders\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[{\"code\":\"unknown_sku\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"}},\"required\":[\"sku\"]}},{\"code\":\"out_of_stock\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"left\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"left\"]}},{\"code\":\"empty_basket\",\"payload\":{\"type\":\"object\",\"properties\":{},\"required\":[]}},{\"code\":\"bad_quantity\",\"payload\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"qty\"]}}]}}", run0, true, false, false, NULL},
  {"orders::get", "{\"type\":\"registerfunction\",\"id\":\"orders::get\",\"description\":\"One order\",\"request_format\":{\"type\":\"object\",\"properties\":{\"id\":{\"type\":\"string\"}},\"required\":[\"id\"],\"title\":\"get input\",\"x-iii-args\":[\"id\"]},\"response_format\":{\"type\":[\"object\",\"null\"],\"properties\":{\"id\":{\"type\":\"string\"},\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"},\"total\":{\"type\":\"number\"},\"at\":{\"type\":\"integer\"}},\"required\":[\"id\",\"sku\",\"qty\",\"total\",\"at\"],\"title\":\"Order\"},\"effects\":{\"list\":[{\"kind\":\"read\",\"name\":\"orders:Orders\",\"place\":{\"memory\":\"Orders\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run1, false, false, false, NULL},
  {"orders::try_place", "{\"type\":\"registerfunction\",\"id\":\"orders::try_place\",\"description\":\"Says in words what happened\",\"request_format\":{\"type\":\"object\",\"properties\":{\"sku\":{\"type\":\"string\"},\"qty\":{\"type\":\"integer\"}},\"required\":[\"sku\",\"qty\"],\"title\":\"try_place input\",\"x-iii-args\":[\"sku\",\"qty\"]},\"response_format\":{\"type\":\"string\"},\"effects\":{\"list\":[{\"kind\":\"call\",\"function\":\"orders::place\",\"evidence\":\"in code\"},{\"kind\":\"call\",\"function\":\"stock::reserve\",\"from\":{\"function\":\"orders::place\",\"grade\":\"declared\"}},{\"kind\":\"read\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"orders::place\",\"grade\":\"declared\"}},{\"kind\":\"write\",\"name\":\"stock:Stock\",\"place\":{\"memory\":\"Stock\"},\"from\":{\"function\":\"orders::place\",\"grade\":\"declared\"}},{\"kind\":\"call\",\"function\":\"pricing::quote\",\"from\":{\"function\":\"orders::place\",\"grade\":\"declared\"}},{\"kind\":\"write\",\"name\":\"orders:Orders\",\"place\":{\"memory\":\"Orders\"},\"from\":{\"function\":\"orders::place\",\"grade\":\"declared\"}}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]}}", run2, true, false, false, NULL},
  {"orders::observer-1", "{\"type\":\"registerfunction\",\"id\":\"orders::observer-1\",\"description\":\"Runs after orders::place\",\"effects\":{\"list\":[{\"kind\":\"write\",\"name\":\"orders:Log\",\"place\":{\"env\":\"ORDERS_DIR\",\"default\":\"/tmp/iii-orders\"},\"evidence\":\"in code\"}],\"earned_by\":{\"tool\":\"iiic 0.1.0\",\"method\":\"compiled\",\"language\":\"iii\",\"gaps\":[]},\"laws\":[],\"throws\":[]},\"response_format\":{\"type\":\"null\"}}", run3, false, false, false, NULL},
};
static const Observer observers[] = {
  {"{\"type\":\"observe\",\"id\":\"%s\",\"source\":{\"function_id\":\"orders::place\",\"capture\":[\"output\"]},\"target\":{\"function_id\":\"orders::observer-1\"}}"},
};
const Part part_orders = {"orders", functions, 4, observers, 1, write_error, NULL, NULL, false, NULL, NULL};
const Part *const parts[] = {&part_orders};
const int parts_n = 1;
#ifdef __TINYC__
const void *const code_from = first_, *const code_to = 0;
#else
static __attribute__((used)) void none_(void) { }
const void *const code_from = __start_iii_prog, *const code_to = __stop_iii_prog;
#endif
