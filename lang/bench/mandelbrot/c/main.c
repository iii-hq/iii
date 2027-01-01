#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

enum { SIZE = 3001, MAX_ITERATIONS = 50 };

static bool in_set(double real, double imag) {
    double zr = 0.0, zi = 0.0;
    double zr_squared = 0.0, zi_squared = 0.0;
    for (int i = 0; i < MAX_ITERATIONS; i++) {
        zi = 2.0 * zr * zi + imag;
        zr = zr_squared - zi_squared + real;
        zr_squared = zr * zr;
        zi_squared = zi * zi;
        if (zr_squared + zi_squared > 4.0) {
            return false;
        }
    }
    return true;
}

int main(void) {
    if (printf("P4\n%d %d\n", SIZE, SIZE) < 0) {
        return 1;
    }
    for (int y = 0; y < SIZE; y++) {
        uint8_t row[(SIZE + 7) / 8] = {0};
        double imag = 2.0 * y / SIZE - 1.0;
        for (int x = 0; x < SIZE; x++) {
            double real = 2.0 * x / SIZE - 1.5;
            if (in_set(real, imag)) {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        if (fwrite(row, 1, sizeof row, stdout) != sizeof row) {
            return 1;
        }
    }
    return fflush(stdout) == EOF;
}
