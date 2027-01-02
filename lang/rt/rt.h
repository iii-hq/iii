// The runtime of iii: one connection, regions, fibers, JSON. Everything an iii program needs besides its own code.
#pragma once
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>
#ifndef RT // only what a program itself needs: the rest costs a program more to read than its own code
_Noreturn void abort(void);
void *malloc(size_t), free(void *), qsort(void *, size_t, size_t, int (*)(const void *, const void *));
char *getenv(const char *); int atoi(const char *);
double floor(double), ceil(double), round(double), trunc(double), sqrt(double), fabs(double), sin(double), cos(double), tan(double), asin(double), acos(double), atan(double), atan2(double, double), exp(double), log(double), log2(double), log10(double), pow(double, double), fmod(double, double);
#else
#include <stdlib.h>
#include <stdio.h>
#include <math.h>
#endif

#define NEVER(T) __builtin_unreachable()
#define add_over(a, b, r) __builtin_add_overflow(a, b, r)
#define sub_over(a, b, r) __builtin_sub_overflow(a, b, r)
#define mul_over(a, b, r) __builtin_mul_overflow(a, b, r)
#define LIKELY(x) __builtin_expect(!!(x), 1)
#define UNLIKELY(x) __builtin_expect(!!(x), 0)
#define NOINLINE __attribute__((noinline))
#define COLD __attribute__((cold, noinline))

typedef struct { const char *p; int64_t n; } Str;
#define S(lit) ((Str){lit, sizeof(lit) - 1})
static inline bool str_eq(Str a, Str b) { return a.n == b.n && memcmp(a.p, b.p, (size_t)a.n) == 0; }
int str_cmp(Str a, Str b);
struct Ctx_;
void hold_part(struct Ctx_ *c); void hold_folder(Str p);
void str_add(struct Ctx_ *c, Str *s, const char *p, size_t n);

// ── regions: every invocation owns one, and it goes in one step when the invocation ends
typedef struct Chunk { struct Chunk *next; size_t cap; char data[]; } Chunk;
// `mixed`: there is more in it than what starts it, such as a map and the keys that were moved with it.
typedef struct Big { struct Big *next; void *p; size_t n; bool mapped, mixed; } Big;
// A long text that grows: where it ends, and where its room does.
typedef struct Grow { struct Grow *next; char *end, *room; } Grow;
// `got` is how much memory it asked for since it began.
typedef struct { char *at, *end; Chunk *chunks; Big *big; Grow *grow; size_t got; int32_t n; } Region;
void *region_slow(Region *r, size_t n) __attribute__((malloc));
static inline void *region_alloc(Region *r, size_t n) {
  n = (n + 7) & ~(size_t)7;
  if (LIKELY((size_t)(r->end - r->at) >= n)) { void *p = r->at; r->at += n; return p; }
  return region_slow(r, n);
}
void region_drop(Region *r);
// What is made after a mark goes with one step back to it: a turn of a loop, or a statement whose value is only numbers.
typedef Region Mark;
void region_back(Region *r, Mark *m);
static inline void region_reset(Region *r, Mark *m) { if (LIKELY(r->chunks == m->chunks && r->big == m->big)) { r->at = m->at; r->grow = m->grow; } else region_back(r, m); }
// A loop that carries values from turn to turn: `region_cut` puts what was made since the mark aside, the values move, the rest goes.
#define CARRY ((size_t)1 << 20)
// What is left of a limit.
#define LESS(most, s) ((most) > (s) ? (most) - (s) : 0)
void region_cut(Region *r, Mark *m, Region *old);
void region_free(Region *old, Mark *m);
void *region_big(Region *r, size_t n, bool zero) __attribute__((malloc)); // on its own, so that it can go on its own
void region_unbig(Region *r, void *p);

// A turn of a loop that waits has a region of its own: `step` starts one and ends the one before, `step_keep` leaves the loop.
struct Ctx_;
void step(struct Ctx_ *c, Region *up);
void step_end(struct Ctx_ *c, Region *up);
void step_keep(struct Ctx_ *c, Region *up);

typedef struct Fiber Fiber;
typedef struct Invocation Invocation;
typedef struct Task Task;
typedef struct Stream Stream, *StreamP;
typedef struct Clean Clean;
struct Ctx_;
typedef struct Ctx_ {
  Region *rg;
  Invocation *inv;
  Fiber *fiber;
  Stream *out;       // what `yield` adds to
  void **catch;      // where a failure lands
  Clean *clean;      // what has to happen when this ends, however it ends
  int32_t err;       // the enum of the typed error on its way out, 0 for none
  void *errv;
  Str fail_code, fail_msg; // a failure outside of `throws`
  bool of_call;      // it is the one of a call
  Str bag;           // the baggage of what is called from here, when it has its own
} Ctx;

_Noreturn void iii_fail(Ctx *c, Str code, Str msg);
_Noreturn COLD void iii_trap(Ctx *c, const char *what, int line);
static inline void *alloc(Ctx *c, size_t n) { return region_alloc(c->rg, n); }

static inline int64_t i_add(Ctx *c, int64_t a, int64_t b, int l) { int64_t r; if (UNLIKELY(add_over(a, b, &r))) iii_trap(c, "integer overflow", l); return r; }
static inline int64_t i_sub(Ctx *c, int64_t a, int64_t b, int l) { int64_t r; if (UNLIKELY(sub_over(a, b, &r))) iii_trap(c, "integer overflow", l); return r; }
static inline int64_t i_mul(Ctx *c, int64_t a, int64_t b, int l) { int64_t r; if (UNLIKELY(mul_over(a, b, &r))) iii_trap(c, "integer overflow", l); return r; }
static inline int64_t i_div(Ctx *c, int64_t a, int64_t b, int l) { if (UNLIKELY(b == 0 || (b == -1 && a == INT64_MIN))) iii_trap(c, "division", l); return a / b; }
static inline int64_t i_rem(Ctx *c, int64_t a, int64_t b, int l) { if (UNLIKELY(b == 0 || (b == -1 && a == INT64_MIN))) iii_trap(c, "division", l); return a % b; }
static inline bool bit_at(const uint8_t *p, int64_t i) { return p[(uint64_t)i >> 3] >> (i & 7) & 1; }
static inline void bit_put(uint8_t *p, int64_t i, bool v) { uint8_t *b = p + ((uint64_t)i >> 3); *b = (uint8_t)((*b & ~(1u << (i & 7))) | ((unsigned)v << (i & 7))); }
static inline int64_t idx(Ctx *c, int64_t i, int64_t n, int l) { if (UNLIKELY((uint64_t)i >= (uint64_t)n)) iii_trap(c, "index out of bounds", l); return i; }
#define U_MUL(T, a, b, r) __builtin_mul_overflow(a, b, r)
#define WHOLE(P, T) \
  static inline T P##_add(Ctx *c, T a, T b, int l) { T r = (T)(a + b); if (UNLIKELY(r < a)) iii_trap(c, "integer overflow", l); return r; } \
  static inline T P##_sub(Ctx *c, T a, T b, int l) { T r = (T)(a - b); if (UNLIKELY(a < b)) iii_trap(c, "integer overflow", l); return r; } \
  static inline T P##_mul(Ctx *c, T a, T b, int l) { T r; if (UNLIKELY(U_MUL(T, a, b, &r))) iii_trap(c, "integer overflow", l); return r; } \
  static inline T P##_div(Ctx *c, T a, T b, int l) { if (UNLIKELY(b == 0)) iii_trap(c, "division", l); return a / b; } \
  static inline T P##_rem(Ctx *c, T a, T b, int l) { if (UNLIKELY(b == 0)) iii_trap(c, "division", l); return a % b; } \
  static inline T to_##P(Ctx *c, int64_t v, int l) { if (UNLIKELY(v < 0 || (uint64_t)v > (T)-1)) iii_trap(c, "number out of range", l); return (T)v; } \
  static inline T u_to_##P(Ctx *c, uint64_t v, int l) { if (UNLIKELY(v > (T)-1)) iii_trap(c, "number out of range", l); return (T)v; }
WHOLE(u8, uint8_t) WHOLE(u32, uint32_t) WHOLE(u64, uint64_t)
static inline int64_t u_to_i(Ctx *c, uint64_t v, int l) { if (UNLIKELY(v > INT64_MAX)) iii_trap(c, "number out of range", l); return (int64_t)v; }
static inline int64_t shift(Ctx *c, int64_t s, int64_t bits, int l) { if (UNLIKELY((uint64_t)s >= (uint64_t)bits)) iii_trap(c, "shift out of range", l); return s; }
int64_t f_to_i(Ctx *c, double d, int line);

// ── growing text
typedef struct { char *p; size_t n, cap; } Buf;
void buf_grow(Buf *b, size_t more);
static inline void buf_need(Buf *b, size_t more) { if (UNLIKELY(b->cap - b->n < more)) buf_grow(b, more); }
static inline void put_raw(Buf *b, const char *s, size_t n) { buf_need(b, n); memcpy(b->p + b->n, s, n); b->n += n; }
#define put_lit(b, lit) put_raw(b, lit, sizeof(lit) - 1)
static inline void put_c(Buf *b, char ch) { buf_need(b, 1); b->p[b->n++] = ch; }
void put_int(Buf *b, int64_t v);
void put_float(Buf *b, double v);
void put_uint(Buf *b, uint64_t v);
void console(const char *p, size_t n);
Str fixed(Ctx *c, double v, int64_t digits);
void put_str(Buf *b, Str s); // quoted and escaped
// What another worker said of its error, or the name of it.
static inline Str said_or(Str said, Str name) { return said.n ? said : name; }
extern Buf scratch;
Str str_of_buf(Ctx *c, const char *p, size_t n);

// ── text, bytes and numbers that only compute. The last argument is the line, for what can stop.
typedef struct { uint64_t lo; int64_t hi, scale; } Dec; // a whole number of 38 figures, and how many of them are after the point
Dec dec_add(Ctx *c, Dec a, Dec b, int l), dec_sub(Ctx *c, Dec a, Dec b, int l), dec_mul(Ctx *c, Dec a, Dec b, int l), dec_div(Ctx *c, Dec a, Dec b, int l), dec_neg(Ctx *c, Dec a, int l), dec_int(Ctx *c, int64_t v, int l), dec_uint(Ctx *c, uint64_t v, int l), dec_lit(Str s);
int dec_cmp(Dec a, Dec b);
void put_dec(Buf *b, Dec d), put_dec_raw(Buf *b, Dec d), put_b64(Buf *b, Str v);

// ── reading JSON
typedef struct { const char *p, *e; Region *rg; const char *why; int depth; bool at, strict; } In; // `at`: `why` names a field. `strict`: a field that nobody knows is a fault
static inline void ws(In *in) { while (in->p < in->e && (*in->p == ' ' || *in->p == '\n' || *in->p == '\t' || *in->p == '\r')) in->p++; }
static inline bool take(In *in, char ch) { if (LIKELY(in->p < in->e && *in->p == ch)) { in->p++; return true; } ws(in); if (in->p < in->e && *in->p == ch) { in->p++; return true; } return false; }
bool get_str(In *in, Str *out);
bool get_int(In *in, int64_t *out);
bool get_float(In *in, double *out);
bool get_bool(In *in, bool *out);
bool get_dec(In *in, Dec *d), get_b64(In *in, Str *v);
bool get_null(In *in); // takes a null if one is there
bool get_skip(In *in, Str *raw);
static inline bool bad(In *in, const char *why) { if (!in->why) in->why = why; return false; }
static inline bool bad_at(In *in, const char *why) { if (!in->at) in->why = why; in->at = true; return false; }
bool bad_is(In *in, const char *from, const char *why);
bool other_field(In *in, Str k, const char *names);

// ── the program, as the compiler describes it
typedef struct Function {
  const char *id;
  const char *registration;  // the whole `registerfunction` message
  void (*run)(Ctx *c, Str data, Buf *out);
  bool calls;                // it may wait for the mesh, so it needs a stack of its own
  bool loops;                // it may compute for long, so it has one too
  bool event;                // `event`: it is there to be observed
  bool free;                 // it looks at nothing that only this process has: another core can run it
  bool (*seek)(Ctx *c, Str args, Str data); // of an event: whether an observer that asks for this gets this call
  const struct Function *joins, *leaves;    // of an event: what runs when somebody starts to observe it, or no longer does
  const char *all;           // of an offer: the parameter that is all that the caller sends, beside those that are given
  bool hidden;               // `unobservable`: a trace does not show what it took and answered
} Function;
typedef struct { const char *message; } Observer; // `%s` takes a fresh id
// One worker. A program is one of them, or several that share a process and call each other without the engine.
typedef struct {
  const char *name;
  const Function *functions; int functions_n;
  const Observer *observers; int observers_n;
  void (*write_error)(Ctx *c, Buf *out);
  void (*load)(Ctx *c);     // reads the tables that have a file, when there are any
  void (*program)(Ctx *c);  // `fn main()` or the tests, when there are any
  bool asks;                // some function looks at who called it
  const Function *start, *stop; // before the mesh can call it, and after the last call
  void (*places)(Ctx *c);   // what its resources name, when they name something
} Part;
extern const Part *const parts[];
extern const int parts_n;

// ── the mesh
typedef struct { int32_t slot; } Pending;
// How a call goes, when its `with { .. }` says something. It is read by the next `call_begin`.
typedef struct { Str metadata, space, queue; bool queued, alone; int64_t timeout; Str trace, bag, through; } Under;
extern const Under *under;
extern bool shared; // the next call only reads, and the same one that is on its way at this moment has its answer
Str call_caller(Ctx *c), call_metadata(Ctx *c); bool call_baggage(Ctx *c, Str key, Str *out), call_observer(Ctx *c, Str *out);
void log_say(int level, Str text, Str data);
size_t call_begin(Ctx *c, Str function_id, Pending *p); // then write the payload to `tx`
void call_end(size_t frame);
extern Buf tx;
typedef struct { bool ok; Str value; Str code, msg, details; } Reply;
Reply call_wait(Ctx *c, Pending p);
_Noreturn void reply_fail(Ctx *c, Reply r);
bool attempt(Ctx *c, void (*f)(Ctx *c, void *env, int64_t), void *env, Reply *r); // false when a call in it failed

// runs f(c, env, i) for each i below n, at most `width` at once, each on a stack of its own
void each(Ctx *c, int64_t n, int width, void (*f)(Ctx *c, void *env, int64_t i), void *env);
// runs these at once. Each has its own error, for the place where its value is used.
typedef struct { void (*f)(Ctx *c, void *env, int64_t); void *env; int32_t err; void *errv; } Job;
void together(Ctx *c, int64_t n, Job *jobs);

// ── what runs beside the rest, what has to happen at the end, what is tried again
Task *task_start(Ctx *c, void (*f)(Ctx *c, void *env, int64_t), void *env);
void *task_join(Ctx *c, Task *t); // gives `env`
void tasks_end(Ctx *c);
// A stream: elements as JSON, one after the other. The function that makes them runs as far as somebody reads.
Stream *stream_start(Ctx *c, void (*f)(Ctx *c, void *env, int64_t), void *env);
Buf *yield_begin(Ctx *c);
void yield_end(Ctx *c);
bool stream_next(Ctx *c, Stream *s, bool (*load)(In *in, void *at), void *at);
bool stream_mixed(Ctx *c, Stream *s, bool (*load)(In *in, void *at), void *at);
bool stream_text(Ctx *c, Stream *s, Str *at);
void stream_close(Ctx *c, Stream *s), stream_stop(Ctx *c, Stream *s);
void stream_share(Ctx *c, Stream *s);  // it gets a name that another worker can read it by
void stream_answer(Ctx *c, Stream *s); // the call has its answer now, and the elements follow
void put_stream(Buf *b, const Stream *s);
bool get_stream(In *in, Stream **s);
void task_quiet(Task *t); // an observer: what goes wrong in it is told, and is nobody's failure
void watch_start(Ctx *c, const char *source, void (*f)(Ctx *c, void *env, int64_t), bool (*load)(In *in, void *env), void *env, size_t size, void (*save)(Buf *b, void *env)); // with `save` it answers for the function
void clean_later(Ctx *c, void (*f)(Ctx *c, void *env, int64_t), void *env);
// A function under an id that is known only while the program runs. `f` has its registration without the id, and what it
// is about in place of the id; what is written between the two calls goes along with every call of it.
Buf *offer_begin(void); void offer_end(Ctx *c, const Function *f, Str id, Str about, Str metadata); bool offer_over(Ctx *c, Str id);
void task_bag(Ctx *c, Str more); // what the next task or call apart has in its baggage besides
void observe_start(Ctx *c, Str id, Str source, Str to, Str to_space, Str args, Str when, Str space, Buf capture, Str metadata, int64_t times, int64_t expires, const Function *news);
void apart(Ctx *c, const Function *f, Str metadata, Str trace); // with what `offer_begin` was given: it runs on by itself
void clean_to(Ctx *c, Clean *to);
void again_until(Ctx *c, int64_t times, void (*f)(Ctx *c, void *env, int64_t), void *env);
void nap(Ctx *c, int64_t ms);

// ── resources
typedef struct Entry { uint64_t hash; Str key; void *value; struct Entry *next_retired; uint64_t stamp, nth; } Entry;
// `order`: the entries in the order in which their keys came, and NULL where one went. `nth` is the place of an entry in it.
typedef struct Table { Entry **slots, **order; size_t cap, n, used, ordered, order_cap; Buf log; int fd; const char *path; struct Table *next_log; } Table;
void table_note(Table *t, Str key, const Buf *value); // for a table with a file; no value: the key goes
void table_open(Ctx *c, Table *t, Str path, bool (*set)(Ctx *c, Str key, Str text));
void *table_get(Table *t, Str key);
int64_t table_len(Table *t); bool table_drop(Table *t, Str key);
void table_set(Table *t, Str key, void *value_block); // value_block: from `keep_alloc`
bool table_delete(Table *t, Str key);
void table_clear(Table *t);
Table *group_at(Table *t, Str group, bool make); void group_tidy(Table *t, Str group); void groups_clear(Table *t); Str group_key(Ctx *c, Str group, Str key);
bool get_whole(In *in, Str *raw); void unquote(Buf *b);
bool json_same(Str a, Str b); int64_t json_depth(Str s);
void buf_insert(Buf *b, size_t at, const char *p, size_t n);
bool emit_heard(Str id, void **who); void emit_only(Str only); size_t emit_begin(Ctx *c, Str id); void emit_end(size_t at);
int64_t draw(Ctx *c, int64_t n); int64_t any_int(Ctx *c); Str any_text(Ctx *c); Str any_text_of(Ctx *c, Str start, int64_t least, int64_t most); // choices of a test that takes any value
Buf *drawn(const char *name); void draw_mark(void); void draw_again(void);
Entry **table_all(Ctx *c, Table *t, int64_t *n); // in the order in which their keys came
Entry **table_said(Ctx *c, Table *t, int64_t *n); // by their keys: for a law, two tables with the same in them are the same
bool copies(const Ctx *c);
Str *folder_all(Ctx *c, Str folder, int64_t *n);  // the keys, in order
typedef struct { char *at; } Keep;
bool folder_get(Ctx *c, Str folder, Str key, Str *text);
void folder_set(Ctx *c, Str folder, Str key, Str text);
bool folder_delete(Ctx *c, Str folder, Str key);
Str env_or(const char *key, const char *otherwise);

int64_t now_ms(void);
Str uuid_text(Ctx *c); double random_float(void);
Str time_text(Ctx *c, int64_t ms); bool text_time(Str s, int64_t *out);
bool text_int(Str s, int64_t *out); bool text_float(Str s, double *out);
Str str_lower(Ctx *c, Str s); Str str_upper(Ctx *c, Str s); Str str_trim(Str s); Str str_replace(Ctx *c, Str s, Str a, Str b); int64_t str_parts(Str s, Str by); Str str_part(Str *rest, Str by);
bool str_has(Str s, Str what); bool str_starts(Str s, Str what);
Str str_slice(Ctx *c, Str s, int64_t a, int64_t b, int line);
Str bytes_slice(Ctx *c, Str s, int64_t a, int64_t b, int line);

// ── maps: open addressing, one array, no marks for what was deleted. A key that is all zero has a place of its own.
extern uint64_t hash_seed;
static inline uint64_t hash_int(uint64_t x) { __uint128_t m = (__uint128_t)(x ^ hash_seed) * 0x9e3779b97f4a7c15ull; return (uint64_t)m ^ (uint64_t)(m >> 64); }
uint64_t hash_str(Str s);
#define KEY_INT(a, b) ((a) == (b))
#define FREE_INT(k) ((k) == 0)
#define KEY_STR(a, b) str_eq(a, b)
#define FREE_STR(k) ((k).n == 0)
#define MAP(M, K, V, HASH, SAME, FREE) \
  typedef struct { K k; V v; } M##_slot; \
  struct M { M##_slot *s; int64_t n, cap; bool zero; V v0; }; \
  MAP_CORE(M, K, V, HASH, SAME, FREE, &m->v0, m->v0 = v) \
  static inline M M##_copy(Region *r, M m) { if (m.cap) { M##_slot *s = region_big(r, (size_t)m.cap * sizeof *s, false); memcpy(s, m.s, (size_t)m.cap * sizeof *s); m.s = s; } return m; }
// A map whose values have such a map in them: first what it is, with the value of the empty key elsewhere, and its functions when the values are known.
#define MAP_TYPE(M, K, V) typedef struct M##_slot M##_slot; struct M { M##_slot *s; int64_t n, cap; bool zero; V *z; };
#define MAP_WORKS(M, K, V, HASH, SAME, FREE) \
  struct M##_slot { K k; V v; }; \
  static NOINLINE V *M##_z(Region *r, V v) { V *z = region_alloc(r, sizeof *z); *z = v; return z; } \
  MAP_CORE(M, K, V, HASH, SAME, FREE, m->z, m->z = M##_z(r, v)) \
  static inline M M##_copy(Region *r, M m) { if (m.cap) { M##_slot *s = region_big(r, (size_t)m.cap * sizeof *s, false); memcpy(s, m.s, (size_t)m.cap * sizeof *s); m.s = s; } if (m.zero) m.z = M##_z(r, *m.z); return m; }
#define MAP_CORE(M, K, V, HASH, SAME, FREE, ZERO, ZERO_IS) \
  static inline V *M##_at(const M *m, K k) { \
    if (UNLIKELY(FREE(k))) return m->zero ? (V *)ZERO : NULL; \
    if (UNLIKELY(!m->cap)) return NULL; \
    for (uint64_t mask = (uint64_t)m->cap - 1, i = HASH(k) & mask;; i = (i + 1) & mask) { if (SAME(m->s[i].k, k)) return &m->s[i].v; if (FREE(m->s[i].k)) return NULL; } \
  } \
  static NOINLINE void M##_grow(Region *r, M *m, int64_t cap) { \
    M##_slot *s = region_big(r, (size_t)cap * sizeof *s, true); uint64_t mask = (uint64_t)cap - 1; \
    for (int64_t j = 0; j < m->cap; j++) if (!FREE(m->s[j].k)) { uint64_t i = HASH(m->s[j].k) & mask; while (!FREE(s[i].k)) i = (i + 1) & mask; s[i] = m->s[j]; } \
    if (m->s) region_unbig(r, m->s); \
    m->s = s; m->cap = cap; \
  } \
  static inline void M##_set(Region *r, M *m, K k, V v) { \
    if (UNLIKELY(FREE(k))) { if (!m->zero) { m->zero = true; m->n++; } ZERO_IS; return; } \
    if (UNLIKELY((m->n + 1) * 4 > m->cap * 3)) M##_grow(r, m, m->cap ? m->cap * 2 : 8); \
    for (uint64_t mask = (uint64_t)m->cap - 1, i = HASH(k) & mask;; i = (i + 1) & mask) { if (FREE(m->s[i].k)) { m->s[i] = (M##_slot){k, v}; m->n++; return; } if (SAME(m->s[i].k, k)) { m->s[i].v = v; return; } } \
  } \
  static inline bool M##_delete(M *m, K k) { \
    if (UNLIKELY(FREE(k))) { bool was = m->zero; m->zero = false; m->n -= was; return was; } \
    V *at = M##_at(m, k); if (!at) return false; \
    uint64_t mask = (uint64_t)m->cap - 1, i = (uint64_t)((M##_slot *)(void *)((char *)at - offsetof(M##_slot, v)) - m->s); \
    for (uint64_t j = (i + 1) & mask; !FREE(m->s[j].k); j = (j + 1) & mask) { uint64_t h = HASH(m->s[j].k) & mask; if (((j - h) & mask) >= ((j - i) & mask)) { m->s[i] = m->s[j]; i = j; } } \
    memset(&m->s[i].k, 0, sizeof m->s[i].k); m->n--; return true; \
  }

// ── sorting by a key, stable. KEY(a, j) is the j-th key of an element as a number that sorts as the key does,
// LESS(a, b) compares whole keys. Digits that are the same everywhere, and keys that are in order already, cost nothing.
#define SORT(NAME, T, ENV, KEYS, KEY, LESS) \
  static void NAME##_merge(T *a, T *t, int64_t n, Ctx *c, ENV *env) { \
    if (n <= 12) { for (int64_t i = 1; i < n; i++) { T x = a[i]; int64_t j = i; while (j > 0 && LESS(x, a[j - 1])) { a[j] = a[j - 1]; j--; } a[j] = x; } return; } \
    int64_t m = n / 2; NAME##_merge(a, t, m, c, env); NAME##_merge(a + m, t, n - m, c, env); \
    if (!LESS(a[m], a[m - 1])) return; \
    memcpy(t, a, (size_t)m * sizeof(T)); int64_t i = 0, j = m, k = 0; \
    while (i < m && j < n) { bool right = LESS(a[j], t[i]); a[k++] = right ? a[j] : t[i]; j += right; i += !right; } \
    while (i < m) a[k++] = t[i++]; \
  } \
  static void NAME(Ctx *c, T *a, int64_t n, ENV *env) { \
    if (n < 2) return; \
    Region *r = c->rg; T *t = region_big(r, (size_t)n * sizeof(T), false), *from = a, *to = t; \
    if (n < 1024 || KEYS == 0) { NAME##_merge(a, t, n, c, env); region_unbig(r, t); return; } \
    for (int k = KEYS - 1; k >= 0; k--) { \
      uint64_t low = KEY(from[0], k), high = low, last = low; bool in_order = true; \
      for (int64_t i = 1; i < n; i++) { uint64_t x = KEY(from[i], k); in_order &= x >= last; last = x; low = x < low ? x : low; high = x > high ? x : high; } \
      if (in_order) continue; \
      int bits = 64 - __builtin_clzll(high - low), passes = (bits + 10) / 11, each_ = (bits + passes - 1) / passes; uint64_t mask = (1ull << each_) - 1; \
      static uint32_t at[6][2048]; \
      if (n > UINT32_MAX) { NAME##_merge(a, t, n, c, env); return; } \
      memset(at, 0, sizeof at); \
      for (int64_t i = 0; i < n; i++) { uint64_t x = KEY(from[i], k) - low; for (int p = 0; p < passes; p++) at[p][x >> (p * each_) & mask]++; } \
      for (int p = 0; p < passes; p++) { \
        uint32_t sum = 0; bool one = false; for (uint64_t d = 0; d <= mask; d++) { uint32_t m = at[p][d]; one |= m == n; at[p][d] = sum; sum += m; } \
        if (one) continue; \
        int s = p * each_; for (int64_t i = 0; i < n; i++) to[at[p][(KEY(from[i], k) - low) >> s & mask]++] = from[i]; \
        T *x = from; from = to; to = x; \
      } \
    } \
    if (from != a) memcpy(a, from, (size_t)n * sizeof(T)); \
    region_unbig(r, t); \
  }
static inline uint64_t key_i(int64_t v) { return (uint64_t)v ^ 1ull << 63; }
static inline uint64_t key_f(double v) { v += 0.0; uint64_t u; memcpy(&u, &v, 8); return u >> 63 ? ~u : u | 1ull << 63; }
extern const void *const code_from, *const code_to; // where the program itself lies: see `in_program`

// A regular expression: its states, the bytes that it can start with, and the table that answers for one byte at a time.
typedef struct { const int32_t *prog; const uint8_t *first, *cls; const uint16_t *next; const uint8_t *end; int32_t k, size, start, groups; bool anchored; } Re;
bool re_is(Ctx *c, const Re *re, Str s);
int64_t *re_scan(Ctx *c, const Re *re, Str s, bool all, int64_t *n);
