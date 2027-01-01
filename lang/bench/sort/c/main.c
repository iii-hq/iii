// Sort records by score, then id, with qsort and a comparison function.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

enum { COUNT = 10000000, SCORES = 1000000 };

// A record to sort: its place in the input, and a score with many ties.
typedef struct {
    uint32_t id;
    uint32_t score;
} Record;

// Marsaglia's xorshift32: the same numbers, from the same seed, in every language.
static uint32_t xorshift32(uint32_t *state) {
    uint32_t x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    return x;
}

// A growable array of records, built one push at a time like the other languages' lists.
typedef struct {
    Record *items;
    size_t count;
    size_t capacity;
} RecordList;

static void push(RecordList *xs, Record x) {
    if (xs->count == xs->capacity) {
        size_t capacity = xs->capacity == 0 ? 4 : xs->capacity * 2;
        Record *items = realloc(xs->items, capacity * sizeof *items);
        if (items == NULL) {
            perror("realloc");
            exit(1);
        }
        xs->items = items;
        xs->capacity = capacity;
    }
    xs->items[xs->count++] = x;
}

static int by_score_then_id(const void *pa, const void *pb) {
    const Record *a = pa, *b = pb;
    if (a->score != b->score) {
        return a->score < b->score ? -1 : 1;
    }
    return (a->id > b->id) - (a->id < b->id);
}

// A polynomial hash of the ids in list order, modulo a prime: it changes when any two
// records swap places, and stays below 2^53, so JavaScript's numbers hold it exactly.
static uint64_t checksum(const RecordList *xs) {
    const uint64_t prime = 1000000007;
    uint64_t hash = 0;
    for (size_t i = 0; i < xs->count; i++) {
        hash = (hash * 31 + xs->items[i].id) % prime;
    }
    return hash;
}

int main(void) {
    uint32_t state = 2463534242u;
    RecordList xs = {0};
    for (uint32_t i = 0; i < COUNT; i++) {
        push(&xs, (Record){.id = i, .score = xorshift32(&state) % SCORES});
    }
    qsort(xs.items, xs.count, sizeof *xs.items, by_score_then_id);
    printf("%llu\n", (unsigned long long)checksum(&xs));
    free(xs.items);
    return 0;
}
