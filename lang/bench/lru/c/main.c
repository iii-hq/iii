// LRU cache benchmark: a doubly linked list of nodes, most recently used at the front, and a
// hash index from key to node.
//
// The nodes are one array allocated for the cache's capacity and linked by index; a full
// cache reuses its least recently used node for the new key. C has no standard hash map,
// so the index is the textbook one: open addressing with linear probing, sized once to stay
// at most half full.
#include <inttypes.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define NONE UINT32_MAX

typedef struct {
    uint64_t key;
    uint64_t value;
    uint32_t prev;
    uint32_t next;
} Node;

typedef struct {
    uint64_t key;
    uint32_t node; // NONE when the slot is empty
} Slot;

typedef struct {
    Node *nodes;
    uint32_t count;
    uint32_t capacity;
    uint32_t head; // most recently used
    uint32_t tail; // least recently used
    Slot *index;
    size_t mask; // index slots minus one
} Lru;

static void *xmalloc(size_t size) {
    void *p = malloc(size);
    if (p == NULL) {
        perror("malloc");
        exit(1);
    }
    return p;
}

// SplitMix64's finalizer: every bit of the key moves the low bits the index uses.
static uint64_t hash_u64(uint64_t x) {
    x ^= x >> 30;
    x *= 0xbf58476d1ce4e5b9ULL;
    x ^= x >> 27;
    x *= 0x94d049bb133111ebULL;
    return x ^ (x >> 31);
}

static void lru_init(Lru *c, uint32_t capacity) {
    c->nodes = xmalloc(capacity * sizeof *c->nodes);
    c->count = 0;
    c->capacity = capacity;
    c->head = NONE;
    c->tail = NONE;
    size_t slots = 16;
    while (slots < 2 * (size_t)capacity) {
        slots *= 2;
    }
    c->index = xmalloc(slots * sizeof *c->index);
    for (size_t i = 0; i < slots; i++) {
        c->index[i].node = NONE;
    }
    c->mask = slots - 1;
}

static void lru_free(Lru *c) {
    free(c->nodes);
    free(c->index);
}

// The index slot holding `key`, or the empty slot where it would go.
static Slot *find(const Lru *c, uint64_t key) {
    size_t i = hash_u64(key) & c->mask;
    while (c->index[i].node != NONE && c->index[i].key != key) {
        i = (i + 1) & c->mask;
    }
    return &c->index[i];
}

// Removes `key` from the index, moving later entries of its run back into the gap where
// their probe allows, so that every lookup still reaches its key.
static void unindex(Lru *c, uint64_t key) {
    Slot *s = find(c, key);
    size_t gap = (size_t)(s - c->index);
    for (size_t i = (gap + 1) & c->mask; c->index[i].node != NONE; i = (i + 1) & c->mask) {
        size_t home = hash_u64(c->index[i].key) & c->mask;
        if (((i - home) & c->mask) >= ((i - gap) & c->mask)) {
            c->index[gap] = c->index[i];
            gap = i;
        }
    }
    c->index[gap].node = NONE;
}

static void unlink_node(Lru *c, uint32_t n) {
    Node *node = &c->nodes[n];
    if (node->prev != NONE) {
        c->nodes[node->prev].next = node->next;
    } else {
        c->head = node->next;
    }
    if (node->next != NONE) {
        c->nodes[node->next].prev = node->prev;
    } else {
        c->tail = node->prev;
    }
}

static void push_front(Lru *c, uint32_t n) {
    c->nodes[n].prev = NONE;
    c->nodes[n].next = c->head;
    if (c->head != NONE) {
        c->nodes[c->head].prev = n;
    } else {
        c->tail = n;
    }
    c->head = n;
}

// Looks `key` up; on a hit stores its value in *value, makes it the most recently used and
// returns true.
static bool lru_get(Lru *c, uint64_t key, uint64_t *value) {
    uint32_t n = find(c, key)->node;
    if (n == NONE) {
        return false;
    }
    unlink_node(c, n);
    push_front(c, n);
    *value = c->nodes[n].value;
    return true;
}

static void lru_put(Lru *c, uint64_t key, uint64_t value) {
    Slot *s = find(c, key);
    if (s->node != NONE) {
        c->nodes[s->node].value = value;
        unlink_node(c, s->node);
        push_front(c, s->node);
        return;
    }
    uint32_t n;
    if (c->count < c->capacity) {
        n = c->count++;
    } else {
        n = c->tail;
        unlink_node(c, n);
        unindex(c, c->nodes[n].key);
        s = find(c, key); // the removal may have moved the empty slot
    }
    c->nodes[n].key = key;
    c->nodes[n].value = value;
    push_front(c, n);
    s->key = key;
    s->node = n;
}

// The suite's generator.
static uint32_t xorshift32(uint32_t *state) {
    uint32_t x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    return *state = x;
}

// 10 million operations on a cache of 100,000: 70% gets, 30% puts, keys uniform below
// 200,000. Each operation draws its key, then its kind; a put stores the operation's
// number. Checksum: hits + sum of the values found + entries left.
int main(void) {
    const uint32_t capacity = 100000;
    const uint32_t keys = 200000;
    const uint64_t ops = 10000000;
    uint32_t prng = 2463534242u;
    Lru cache;
    lru_init(&cache, capacity);
    uint64_t hits = 0, found = 0;
    for (uint64_t i = 0; i < ops; i++) {
        uint64_t key = xorshift32(&prng) % keys;
        if (xorshift32(&prng) % 10 < 7) {
            uint64_t value;
            if (lru_get(&cache, key, &value)) {
                hits++;
                found += value;
            }
        } else {
            lru_put(&cache, key, i);
        }
    }
    printf("%" PRIu64 "\n", hits + found + cache.count);
    lru_free(&cache);
    return 0;
}
