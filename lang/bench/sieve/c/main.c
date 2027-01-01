// Sieve of Eratosthenes for the primes below LIMIT, ROUNDS times from scratch: the same
// algorithm as the Kova program, on a plain array with no checks. Prints the sum over the
// rounds of the number of primes plus their sum.
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define LIMIT 50000000
#define ROUNDS 4

// Marks which numbers below `limit` are prime: is_prime[n] says whether n is. Each prime p
// crosses out its multiples from p * p on, as the smaller ones were crossed out by a
// smaller prime. The caller frees the array.
static bool *sieve(size_t limit) {
    bool *is_prime = malloc(limit);
    if (!is_prime) {
        perror("malloc");
        exit(1);
    }
    memset(is_prime, true, limit);
    is_prime[0] = false;
    is_prime[1] = false;
    for (size_t p = 2; p * p < limit; p++) {
        if (is_prime[p]) {
            for (size_t multiple = p * p; multiple < limit; multiple += p) {
                is_prime[multiple] = false;
            }
        }
    }
    return is_prime;
}

// The number of primes the sieve marked, plus their sum.
static uint64_t count_plus_sum(const bool *is_prime, size_t limit) {
    uint64_t count = 0;
    uint64_t sum = 0;
    for (size_t n = 0; n < limit; n++) {
        if (is_prime[n]) {
            count++;
            sum += n;
        }
    }
    return count + sum;
}

int main(void) {
    uint64_t checksum = 0;
    for (int round = 0; round < ROUNDS; round++) {
        bool *is_prime = sieve(LIMIT);
        checksum += count_plus_sum(is_prime, LIMIT);
        free(is_prime);
    }
    printf("%llu\n", (unsigned long long)checksum);
    return 0;
}
