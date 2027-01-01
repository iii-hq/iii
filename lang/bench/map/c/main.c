// The map benchmark in C: N random u64 keys put into a hash map, 2N lookups of which half
// miss, half of the keys removed, then every key looked up again.
//
// C has no standard hash map, so the program has the textbook one: open addressing with
// linear probing over slots that hold key and value inline, at most half full, doubling
// as it fills. Key 0 marks an empty slot, so a 0 key's entry is kept beside the table.
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define KEY_COUNT 2000000

// xorshift32, the generator every program of the benchmark shares.
static uint32_t prng_state = 2463534242u;

static uint32_t next_u32(void) {
    uint32_t x = prng_state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    return prng_state = x;
}

// A u64 from two draws, the high half first.
static uint64_t next_u64(void) {
    uint64_t high = next_u32();
    return (high << 32) | next_u32();
}

// SplitMix64's finalizer: every bit of the key moves the low bits the table indexes by.
static uint64_t hash_u64(uint64_t x) {
    x ^= x >> 30;
    x *= 0xbf58476d1ce4e5b9ULL;
    x ^= x >> 27;
    x *= 0x94d049bb133111ebULL;
    return x ^ (x >> 31);
}

typedef struct {
    uint64_t key; // 0 when the slot is empty
    uint64_t value;
} Slot;

typedef struct {
    Slot *slots;
    size_t capacity; // 0 or a power of two
    size_t count;    // entries in the table, not counting a 0 key's
    bool has_zero;
    uint64_t zero_value;
} Map;

// The slot holding `key`, or the empty slot where it would go.
static Slot *find(const Map *m, uint64_t key) {
    size_t mask = m->capacity - 1;
    size_t i = hash_u64(key) & mask;
    while (m->slots[i].key != 0 && m->slots[i].key != key) {
        i = (i + 1) & mask;
    }
    return &m->slots[i];
}

static void grow(Map *m) {
    Slot *old = m->slots;
    size_t old_capacity = m->capacity;
    m->capacity = old_capacity == 0 ? 16 : old_capacity * 2;
    m->slots = calloc(m->capacity, sizeof *m->slots);
    if (m->slots == NULL) {
        perror("calloc");
        exit(1);
    }
    for (size_t i = 0; i < old_capacity; i++) {
        if (old[i].key != 0) {
            *find(m, old[i].key) = old[i];
        }
    }
    free(old);
}

// The value of `key` in `*value`; false when it has none.
static bool map_get(const Map *m, uint64_t key, uint64_t *value) {
    if (key == 0) {
        if (!m->has_zero) {
            return false;
        }
        *value = m->zero_value;
        return true;
    }
    if (m->count == 0) {
        return false;
    }
    const Slot *s = find(m, key);
    if (s->key == 0) {
        return false;
    }
    *value = s->value;
    return true;
}

static void map_put(Map *m, uint64_t key, uint64_t value) {
    if (key == 0) {
        m->has_zero = true;
        m->zero_value = value;
        return;
    }
    if (2 * (m->count + 1) > m->capacity) {
        grow(m);
    }
    Slot *s = find(m, key);
    if (s->key == 0) {
        s->key = key;
        m->count++;
    }
    s->value = value;
}

// Removes `key`'s entry, if it has one, and moves later entries of its run back into the
// gap where their probe allows, so that every lookup still reaches its key.
static void map_remove(Map *m, uint64_t key) {
    if (key == 0) {
        m->has_zero = false;
        return;
    }
    if (m->count == 0) {
        return;
    }
    Slot *s = find(m, key);
    if (s->key == 0) {
        return;
    }
    size_t mask = m->capacity - 1;
    size_t gap = (size_t)(s - m->slots);
    for (size_t i = (gap + 1) & mask; m->slots[i].key != 0; i = (i + 1) & mask) {
        size_t home = hash_u64(m->slots[i].key) & mask;
        if (((i - home) & mask) >= ((i - gap) & mask)) {
            m->slots[gap] = m->slots[i];
            gap = i;
        }
    }
    m->slots[gap].key = 0;
    m->count--;
}

static size_t map_len(const Map *m) {
    return m->count + m->has_zero;
}

// What the lookups found: how many hit, and the sum of their values.
typedef struct {
    uint64_t hits;
    uint64_t found;
} Tally;

static void look_up(Tally *t, const Map *m, uint64_t key) {
    uint64_t value;
    if (map_get(m, key, &value)) {
        t->hits++;
        t->found += value;
    }
}

int main(void) {
    uint64_t *keys = malloc(KEY_COUNT * sizeof *keys);
    if (keys == NULL) {
        perror("malloc");
        return 1;
    }
    // Each key's value is its top 24 bits, so the sum of the values found stays exact in JS.
    Map m = {0};
    for (size_t i = 0; i < KEY_COUNT; i++) {
        keys[i] = next_u64();
        map_put(&m, keys[i], keys[i] >> 40);
    }

    // Every key, each followed by a fresh random one, which is almost surely not in the map.
    Tally tally = {0};
    for (size_t i = 0; i < KEY_COUNT; i++) {
        look_up(&tally, &m, keys[i]);
        look_up(&tally, &m, next_u64());
    }

    // The keys at even positions go, and every key is looked for again.
    for (size_t i = 0; i < KEY_COUNT; i += 2) {
        map_remove(&m, keys[i]);
    }
    for (size_t i = 0; i < KEY_COUNT; i++) {
        look_up(&tally, &m, keys[i]);
    }

    printf("%llu\n", (unsigned long long)(tally.hits + tally.found + map_len(&m)));
    free(m.slots);
    free(keys);
    return 0;
}
