// "Ray Tracing in One Weekend", book 1 final scene: 200×112, 4 samples per pixel, depth 50, seed 42.
// Prints width, height and the FNV-1a checksum of the RGB bytes. Build without FP contraction.
#include <inttypes.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

typedef struct { double x, y, z; } Vec3;
static Vec3 v3(double x, double y, double z) { return (Vec3){x, y, z}; }
static Vec3 plus(Vec3 a, Vec3 b) { return v3(a.x + b.x, a.y + b.y, a.z + b.z); }
static Vec3 minus(Vec3 a, Vec3 b) { return v3(a.x - b.x, a.y - b.y, a.z - b.z); }
static Vec3 times(Vec3 a, Vec3 b) { return v3(a.x * b.x, a.y * b.y, a.z * b.z); }
static Vec3 scaled(Vec3 a, double t) { return v3(a.x * t, a.y * t, a.z * t); }
static Vec3 neg(Vec3 a) { return v3(-a.x, -a.y, -a.z); }
static double dot(Vec3 a, Vec3 b) { return a.x * b.x + a.y * b.y + a.z * b.z; }
static Vec3 cross(Vec3 a, Vec3 b) { return v3(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x); }
static double len_sq(Vec3 a) { return dot(a, a); }
static double len(Vec3 a) { return sqrt(len_sq(a)); }
static Vec3 unit(Vec3 a) { return scaled(a, 1.0 / len(a)); }
static bool near_zero(Vec3 a) {
    double s = 1e-8;
    return fabs(a.x) < s && fabs(a.y) < s && fabs(a.z) < s;
}
static Vec3 reflect(Vec3 v, Vec3 n) { return minus(v, scaled(n, 2.0 * dot(v, n))); }
static double dmin(double a, double b) { return b < a ? b : a; }
static Vec3 refract(Vec3 uv, Vec3 n, double eta) {
    double cos_theta = dmin(dot(neg(uv), n), 1.0);
    Vec3 perp = scaled(plus(uv, scaled(n, cos_theta)), eta);
    Vec3 par = scaled(n, -sqrt(fabs(1.0 - len_sq(perp))));
    return plus(perp, par);
}

// xoshiro256** with SplitMix64 seeding.
typedef struct { uint64_t a, b, c, d; } Rng;
static uint64_t split_mix(uint64_t *s) {
    *s += 0x9e3779b97f4a7c15ull;
    uint64_t z = *s;
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
    return z ^ (z >> 31);
}
static uint64_t rot(uint64_t x, int k) { return (x << k) | (x >> (64 - k)); }
static Rng rng_new(uint64_t seed) {
    Rng r;
    r.a = split_mix(&seed);
    r.b = split_mix(&seed);
    r.c = split_mix(&seed);
    r.d = split_mix(&seed);
    return r;
}
static uint64_t next_u64(Rng *r) {
    uint64_t n = rot(r->b * 5, 7) * 9, t = r->b << 17;
    r->c ^= r->a;
    r->d ^= r->b;
    r->b ^= r->c;
    r->a ^= r->d;
    r->c ^= t;
    r->d = rot(r->d, 45);
    return n;
}
static double next_f64(Rng *r) { return (double)(next_u64(r) >> 11) / 9007199254740992.0; }
static double rand_between(Rng *r, double lo, double hi) { return lo + (hi - lo) * next_f64(r); }
static Vec3 random_vec(Rng *r, double lo, double hi) {
    double x = rand_between(r, lo, hi), y = rand_between(r, lo, hi), z = rand_between(r, lo, hi);
    return v3(x, y, z);
}
static Vec3 random_unit_vector(Rng *r) {
    for (;;) {
        Vec3 p = random_vec(r, -1.0, 1.0);
        double l = len_sq(p);
        if (1e-160 < l && l <= 1.0) return scaled(p, 1.0 / sqrt(l));
    }
}
static Vec3 random_in_unit_disk(Rng *r) {
    for (;;) {
        double x = rand_between(r, -1.0, 1.0), y = rand_between(r, -1.0, 1.0);
        Vec3 p = v3(x, y, 0.0);
        if (len_sq(p) < 1.0) return p;
    }
}

typedef struct { Vec3 origin, dir; } Ray;
static Vec3 at(Ray r, double t) { return plus(r.origin, scaled(r.dir, t)); }
enum { LAMBERTIAN, METAL, DIELECTRIC };
typedef struct { int kind; Vec3 albedo; double fuzz, ri; } Material;
typedef struct { Vec3 center; double radius; Material mat; } Sphere;
typedef struct { Vec3 p, normal; Material mat; double t; bool front_face; } Hit;

static bool sphere_hit(const Sphere *s, Ray r, double tmin, double tmax, Hit *out) {
    Vec3 oc = minus(s->center, r.origin);
    double a = len_sq(r.dir), h = dot(r.dir, oc), c = len_sq(oc) - s->radius * s->radius;
    double disc = h * h - a * c;
    if (disc < 0.0) return false;
    double sq = sqrt(disc);
    double root = (h - sq) / a;
    if (root <= tmin || tmax <= root) {
        root = (h + sq) / a;
        if (root <= tmin || tmax <= root) return false;
    }
    Vec3 p = at(r, root);
    Vec3 outward = scaled(minus(p, s->center), 1.0 / s->radius);
    bool ff = dot(r.dir, outward) < 0.0;
    *out = (Hit){p, ff ? outward : neg(outward), s->mat, root, ff};
    return true;
}
static bool hit_world(const Sphere *w, int n, Ray r, double tmin, double tmax, Hit *out) {
    bool any = false;
    double closest = tmax;
    Hit h;
    for (int i = 0; i < n; i++) {
        if (sphere_hit(&w[i], r, tmin, closest, &h)) {
            any = true;
            closest = h.t;
            *out = h;
        }
    }
    return any;
}
static double reflectance(double cosine, double ri) {
    double r0 = (1.0 - ri) / (1.0 + ri);
    r0 = r0 * r0;
    double x = 1.0 - cosine, x2 = x * x;
    return r0 + (1.0 - r0) * (x2 * x2 * x);
}
static bool scatter(Material m, Ray in, Hit hit, Rng *rng, Vec3 *att, Ray *out) {
    switch (m.kind) {
    case LAMBERTIAN: {
        Vec3 dir = plus(hit.normal, random_unit_vector(rng));
        if (near_zero(dir)) dir = hit.normal;
        *att = m.albedo;
        *out = (Ray){hit.p, dir};
        return true;
    }
    case METAL: {
        Vec3 refl = reflect(in.dir, hit.normal);
        Vec3 dir = plus(unit(refl), scaled(random_unit_vector(rng), m.fuzz));
        if (dot(dir, hit.normal) <= 0.0) return false;
        *att = m.albedo;
        *out = (Ray){hit.p, dir};
        return true;
    }
    case DIELECTRIC: {
        double ri = hit.front_face ? 1.0 / m.ri : m.ri;
        Vec3 ud = unit(in.dir);
        double cos_theta = dmin(dot(neg(ud), hit.normal), 1.0);
        double sin_theta = sqrt(1.0 - cos_theta * cos_theta);
        Vec3 dir;
        if (ri * sin_theta > 1.0 || reflectance(cos_theta, ri) > next_f64(rng)) dir = reflect(ud, hit.normal);
        else dir = refract(ud, hit.normal, ri);
        *att = v3(1.0, 1.0, 1.0);
        *out = (Ray){hit.p, dir};
        return true;
    }
    }
    return false;
}
static Vec3 ray_color(Ray r, unsigned depth, const Sphere *w, int n, Rng *rng) {
    if (depth == 0) return v3(0, 0, 0);
    Hit hit;
    if (hit_world(w, n, r, 0.001, INFINITY, &hit)) {
        Vec3 att;
        Ray s;
        if (!scatter(hit.mat, r, hit, rng, &att, &s)) return v3(0, 0, 0);
        return times(att, ray_color(s, depth - 1, w, n, rng));
    }
    double a = 0.5 * (unit(r.dir).y + 1.0);
    return plus(scaled(v3(1, 1, 1), 1.0 - a), scaled(v3(0.5, 0.7, 1.0), a));
}
static uint8_t to_byte(double lin) {
    double g = lin > 0.0 ? sqrt(lin) : 0.0;
    if (g < 0.0) g = 0.0;
    if (g > 0.999) g = 0.999;
    return (uint8_t)(256.0 * g);
}
static uint64_t hash_byte(uint64_t checksum, uint8_t byte) {
    return (checksum ^ byte) * UINT64_C(0x100000001b3);
}

int main(void) {
    Rng rng = rng_new(42);
    static Sphere w[600];
    int n = 0;
    w[n++] = (Sphere){v3(0, -1000, 0), 1000, {LAMBERTIAN, v3(0.5, 0.5, 0.5), 0, 0}};
    for (int a = -11; a < 11; a++) {
        for (int b = -11; b < 11; b++) {
            double choose = next_f64(&rng);
            double x = a + 0.9 * next_f64(&rng);
            double z = b + 0.9 * next_f64(&rng);
            Vec3 center = v3(x, 0.2, z);
            if (len(minus(center, v3(4, 0.2, 0))) <= 0.9) continue;
            Material m;
            if (choose < 0.8) {
                Vec3 p = random_vec(&rng, 0, 1);
                Vec3 q = random_vec(&rng, 0, 1);
                m = (Material){LAMBERTIAN, times(p, q), 0, 0};
            } else if (choose < 0.95) {
                Vec3 alb = random_vec(&rng, 0.5, 1.0);
                double fuzz = rand_between(&rng, 0, 0.5);
                m = (Material){METAL, alb, fuzz, 0};
            } else {
                m = (Material){DIELECTRIC, v3(0, 0, 0), 0, 1.5};
            }
            w[n++] = (Sphere){center, 0.2, m};
        }
    }
    w[n++] = (Sphere){v3(0, 1, 0), 1, {DIELECTRIC, v3(0, 0, 0), 0, 1.5}};
    w[n++] = (Sphere){v3(-4, 1, 0), 1, {LAMBERTIAN, v3(0.4, 0.2, 0.1), 0, 0}};
    w[n++] = (Sphere){v3(4, 1, 0), 1, {METAL, v3(0.7, 0.6, 0.5), 0.0, 0}};

    unsigned width = 200, height = 112, spp = 4, depth = 50;
    double focus = 10.0;
    Vec3 from = v3(13, 2, 3), to = v3(0, 0, 0), up = v3(0, 1, 0);
    // Precomputed tan of half the vertical field of view (20°) and defocus angle (0.6°).
    double h = 0.17632698070846498;
    double vh = 2.0 * h * focus, vw = vh * ((double)width / (double)height);
    Vec3 wv = unit(minus(from, to)), u = unit(cross(up, wv)), v = cross(wv, u);
    Vec3 vu = scaled(u, vw), vv = scaled(neg(v), vh);
    Vec3 du = scaled(vu, 1.0 / width), dv = scaled(vv, 1.0 / height);
    Vec3 ul = minus(minus(minus(from, scaled(wv, focus)), scaled(vu, 0.5)), scaled(vv, 0.5));
    Vec3 p00 = plus(ul, scaled(plus(du, dv), 0.5));
    double dr = focus * 0.005236035605700127;
    Vec3 ddu = scaled(u, dr), ddv = scaled(v, dr);

    uint64_t checksum = UINT64_C(0xcbf29ce484222325);
    double scale = 1.0 / spp;
    for (unsigned j = 0; j < height; j++) {
        for (unsigned i = 0; i < width; i++) {
            Vec3 color = v3(0, 0, 0);
            for (unsigned k = 0; k < spp; k++) {
                double dx = next_f64(&rng) - 0.5, dy = next_f64(&rng) - 0.5;
                Vec3 sample = plus(plus(p00, scaled(du, i + dx)), scaled(dv, j + dy));
                Vec3 p = random_in_unit_disk(&rng);
                Vec3 origin = plus(plus(from, scaled(ddu, p.x)), scaled(ddv, p.y));
                color = plus(color, ray_color((Ray){origin, minus(sample, origin)}, depth, w, n, &rng));
            }
            Vec3 c = scaled(color, scale);
            checksum = hash_byte(checksum, to_byte(c.x));
            checksum = hash_byte(checksum, to_byte(c.y));
            checksum = hash_byte(checksum, to_byte(c.z));
        }
    }
    printf("%u %u %" PRIu64 "\n", width, height, checksum);
    return 0;
}
