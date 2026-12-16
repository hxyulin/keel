#include <cstdio>

extern "C" {
#include "clobber.h"
}

extern "C" long k_asm_mix(long, long, long, long, long, long, long, long);
extern "C" long k_asm_pair(long, long);
extern "C" long k_invoke_mix(const long *, long);

static long limit;

/* Clobbers every caller-saved register first, as any call may. */
extern "C" long mix_may_throw(long a, long b) {
    clobber();
    if (limit-- == 0) throw a * 5 - b;
    return a * 7 + b;
}

static int failures;

static void check(const char *what, long got, long want) {
    if (got != want) {
        printf("%s = %ld, want %ld\n", what, got, want);
        failures++;
    }
}

static long poly(const long *values, int n) {
    long sum = 0;
    for (int i = 0; i < n; i++) sum = sum * 3 + values[i];
    return sum;
}

int main() {
    long a[] = {11, 250, -7, 42, 1 << 20, 9, -1, 77, 0, 0, 0};
    a[8] = a[1] - a[0];
    a[9] = a[2] * a[3] + a[8];
    a[10] = a[9] * 5 + 77;
    check("asm_mix", k_asm_mix(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]), poly(a, 11));

    limit = -1;
    check("asm_pair", k_asm_pair(100, 23), 23 * 7 + 100 + 100);

    long data[40];
    for (int i = 0; i < 40; i++) data[i] = i * i - 13 * i + 5;
    for (long stop = 0; stop <= 8; stop++) {
        long sum = 0, want = 0;
        for (long step = 0; step < 8; step++) {
            const long *p = data + 3 * step;
            long add = p[0] + p[1], sub = p[1] - p[2], mul = p[2] * p[3], bits = p[3] ^ p[0];
            long first = add + mul, second = sub - bits;
            if (step == stop) {
                long values[] = {add, sub, mul, bits, first, sum, first * 5 - second};
                want = poly(values, 7);
                break;
            }
            sum = (sum * 8 + (first * 7 + second)) ^ p[0];
            want = sum;
        }
        limit = stop;
        check("invoke_mix", k_invoke_mix(data, 8), want);
    }
    return failures != 0;
}
