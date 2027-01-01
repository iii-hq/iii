#include <math.h>
#include <stdio.h>

enum { SIZE = 3200, POWER_STEPS = 10 };

static double matrix_entry(int row, int col) {
    int diagonal = row + col;
    return 1.0 / (diagonal * (diagonal + 1) / 2 + row + 1);
}

static void multiply(const double input[], double output[], int size) {
    for (int row = 0; row < size; row++) {
        double sum = 0.0;
        for (int col = 0; col < size; col++) {
            sum += matrix_entry(row, col) * input[col];
        }
        output[row] = sum;
    }
}

static void multiply_transpose(const double input[], double output[], int size) {
    for (int row = 0; row < size; row++) {
        double sum = 0.0;
        for (int col = 0; col < size; col++) {
            sum += matrix_entry(col, row) * input[col];
        }
        output[row] = sum;
    }
}

static void multiply_ata(const double input[], double output[], double intermediate[], int size) {
    multiply(input, intermediate, size);
    multiply_transpose(intermediate, output, size);
}

typedef struct {
    double norm, first_component;
} Estimate;

static Estimate spectral_norm(void) {
    double u[SIZE], v[SIZE] = {0}, intermediate[SIZE] = {0};
    for (int i = 0; i < SIZE; i++) {
        u[i] = 1.0;
    }
    for (int step = 0; step < POWER_STEPS; step++) {
        multiply_ata(u, v, intermediate, SIZE);
        multiply_ata(v, u, intermediate, SIZE);
    }
    double uv = 0.0, vv = 0.0;
    for (int i = 0; i < SIZE; i++) {
        uv += u[i] * v[i];
        vv += v[i] * v[i];
    }
    return (Estimate){.norm = sqrt(uv / vv), .first_component = u[0]};
}

int main(void) {
    Estimate result = spectral_norm();
    printf("%.9f\n%.9f\n", result.norm, result.first_component);
}
