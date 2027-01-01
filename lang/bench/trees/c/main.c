// binary-trees, from the Computer Language Benchmarks Game, single-threaded: perfect
// binary trees built, walked and freed by the million, while one long-lived tree stays
// allocated. One malloc and one free per node, as the Kova program's `indirect` fields do.
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

enum { MIN_DEPTH = 4, MAX_DEPTH = 18 };

// A node holds two subtrees, or none (both NULL).
typedef struct Node {
    struct Node *left;
    struct Node *right;
} Node;

static Node *new_node(Node *left, Node *right) {
    Node *n = malloc(sizeof *n);
    if (n == NULL) {
        perror("malloc");
        exit(1);
    }
    n->left = left;
    n->right = right;
    return n;
}

// A perfect tree `depth` levels deep below its root: 2^(depth+1) - 1 nodes.
static Node *build(uint32_t depth) {
    if (depth == 0) {
        return new_node(NULL, NULL);
    }
    return new_node(build(depth - 1), build(depth - 1));
}

// The number of nodes, counted by visiting each one.
static uint64_t check(const Node *n) {
    if (n->left == NULL) {
        return 1;
    }
    return 1 + check(n->left) + check(n->right);
}

static void free_tree(Node *n) {
    if (n->left != NULL) {
        free_tree(n->left);
        free_tree(n->right);
    }
    free(n);
}

// A stretch tree one level deeper than the deepest, freed at once; then a tree of
// `max_depth` kept to the end, while for each depth from `min_depth` to `max_depth` in
// steps of 2, 2^(max_depth - depth + min_depth) trees of that depth are built, checked
// and freed. Returns the sum of every check.
static uint64_t binary_trees(uint32_t min_depth, uint32_t max_depth) {
    Node *stretch = build(max_depth + 1);
    uint64_t total = check(stretch);
    free_tree(stretch);

    Node *long_lived = build(max_depth);
    for (uint32_t depth = min_depth; depth <= max_depth; depth += 2) {
        uint32_t iterations = UINT32_C(1) << (max_depth - depth + min_depth);
        for (uint32_t i = 0; i < iterations; i++) {
            Node *tree = build(depth);
            total += check(tree);
            free_tree(tree);
        }
    }
    total += check(long_lived);
    free_tree(long_lived);
    return total;
}

int main(void) {
    printf("%" PRIu64 "\n", binary_trees(MIN_DEPTH, MAX_DEPTH));
    return 0;
}
