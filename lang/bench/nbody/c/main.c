#include <math.h>
#include <stdio.h>

#define PI 3.141592653589793
#define SOLAR_MASS (4.0 * PI * PI)
#define DAYS_PER_YEAR 365.24

enum { STEPS = 5000000 };

typedef struct { double x, y, z; } Vec3;
typedef struct {
    Vec3 position, velocity;
    double mass;
} Body;

static Vec3 add(Vec3 a, Vec3 b) {
    return (Vec3){a.x + b.x, a.y + b.y, a.z + b.z};
}

static Vec3 subtract(Vec3 a, Vec3 b) {
    return (Vec3){a.x - b.x, a.y - b.y, a.z - b.z};
}

static Vec3 scale(Vec3 v, double factor) {
    return (Vec3){v.x * factor, v.y * factor, v.z * factor};
}

static double length_squared(Vec3 v) {
    return v.x * v.x + v.y * v.y + v.z * v.z;
}

static void offset_momentum(Body bodies[], size_t count) {
    Vec3 momentum = {0};
    for (size_t i = 0; i < count; i++) {
        momentum = add(momentum, scale(bodies[i].velocity, bodies[i].mass));
    }
    bodies[0].velocity = (Vec3){
        -momentum.x / SOLAR_MASS, -momentum.y / SOLAR_MASS, -momentum.z / SOLAR_MASS
    };
}

static void advance(Body bodies[], size_t count, double dt) {
    for (size_t i = 0; i < count; i++) {
        Body *a = &bodies[i];
        for (size_t j = i + 1; j < count; j++) {
            Body *b = &bodies[j];
            Vec3 delta = subtract(a->position, b->position);
            double distance = sqrt(length_squared(delta));
            double magnitude = dt / (distance * distance * distance);
            a->velocity = subtract(a->velocity, scale(scale(delta, b->mass), magnitude));
            b->velocity = add(b->velocity, scale(scale(delta, a->mass), magnitude));
        }
    }
    for (size_t i = 0; i < count; i++) {
        Body *body = &bodies[i];
        body->position = add(body->position, scale(body->velocity, dt));
    }
}

static double energy(const Body bodies[], size_t count) {
    double total = 0.0;
    for (size_t i = 0; i < count; i++) {
        const Body *a = &bodies[i];
        total += 0.5 * a->mass * length_squared(a->velocity);
        for (size_t j = i + 1; j < count; j++) {
            const Body *b = &bodies[j];
            double distance = sqrt(length_squared(subtract(a->position, b->position)));
            total -= a->mass * b->mass / distance;
        }
    }
    return total;
}

int main(void) {
    Body bodies[] = {
        {.mass = SOLAR_MASS}, // Sun
        { // Jupiter
            {4.84143144246472090e+00, -1.16032004402742839e+00, -1.03622044471123109e-01},
            {1.66007664274403694e-03 * DAYS_PER_YEAR, 7.69901118419740425e-03 * DAYS_PER_YEAR,
             -6.90460016972063023e-05 * DAYS_PER_YEAR},
            9.54791938424326609e-04 * SOLAR_MASS,
        },
        { // Saturn
            {8.34336671824457987e+00, 4.12479856412430479e+00, -4.03523417114321381e-01},
            {-2.76742510726862411e-03 * DAYS_PER_YEAR, 4.99852801234917238e-03 * DAYS_PER_YEAR,
             2.30417297573763929e-05 * DAYS_PER_YEAR},
            2.85885980666130812e-04 * SOLAR_MASS,
        },
        { // Uranus
            {1.28943695621391310e+01, -1.51111514016986312e+01, -2.23307578892655734e-01},
            {2.96460137564761618e-03 * DAYS_PER_YEAR, 2.37847173959480950e-03 * DAYS_PER_YEAR,
             -2.96589568540237556e-05 * DAYS_PER_YEAR},
            4.36624404335156298e-05 * SOLAR_MASS,
        },
        { // Neptune
            {1.53796971148509165e+01, -2.59193146099879641e+01, 1.79258772950371181e-01},
            {2.68067772490389322e-03 * DAYS_PER_YEAR, 1.62824170038242295e-03 * DAYS_PER_YEAR,
             -9.51592254519715870e-05 * DAYS_PER_YEAR},
            5.15138902046611451e-05 * SOLAR_MASS,
        },
    };
    size_t count = sizeof bodies / sizeof bodies[0];
    offset_momentum(bodies, count);
    printf("%.9f\n", energy(bodies, count));
    for (int step = 0; step < STEPS; step++) {
        advance(bodies, count, 0.01);
    }
    printf("%.9f\n", energy(bodies, count));
}
