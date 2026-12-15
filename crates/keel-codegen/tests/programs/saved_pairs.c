#include <stdint.h>
#include <stdio.h>

#include "clobber.h"

int64_t p_args(int64_t *p);
void p_wrap(void *, void *, uint32_t, void *, void *, uint32_t, void *, uint64_t);
int64_t p_slot(int64_t x, int64_t *p);
int64_t p_pinned(int64_t x, int64_t *p);
double p_float(double x);
int64_t p_wide(int64_t x, int64_t *p);

static uint64_t wrapped;

int64_t p_callee(int64_t a, int64_t b, int64_t *p) {
    int64_t result = a + 2 * b + *p;
    clobber();
    return result;
}

void p_body(void *a, void *b, uint32_t c, void *d, void *e, uint32_t f, void *g, uint64_t h) {
    wrapped = (a == b) + c + (d == e) + f + (g != 0) + h;
    clobber();
}

double p_scale(double x) {
    clobber();
    return 2 * x;
}

/* x19-x28 and d8-d15 as the last call left them. */
uint64_t saved[18];

/* Calls `function` with `a` in x0, `b` in x1, 2 to 7 in x2 to x7 and `d` in
 * d0, with known values in every callee-saved register, and records those
 * registers afterwards. Gives x0; `*result` takes d0. */
static int64_t call_with_sentinels(void *function, int64_t a, int64_t *b, double d, double *result) {
    register int64_t x0 __asm__("x0") = a;
    register int64_t *x1 __asm__("x1") = b;
    register double d0 __asm__("d0") = d;
    register void *x16 __asm__("x16") = function;
    __asm__ volatile(
        "mov x19, #19\n\tmov x20, #20\n\tmov x21, #21\n\tmov x22, #22\n\t"
        "mov x23, #23\n\tmov x24, #24\n\tmov x25, #25\n\tmov x26, #26\n\t"
        "mov x27, #27\n\tmov x28, #28\n\t"
        "fmov d8, #8.0\n\tfmov d9, #9.0\n\tfmov d10, #10.0\n\tfmov d11, #11.0\n\t"
        "fmov d12, #12.0\n\tfmov d13, #13.0\n\tfmov d14, #14.0\n\tfmov d15, #15.0\n\t"
        "mov x2, #2\n\tmov x3, #3\n\tmov x4, #4\n\tmov x5, #5\n\tmov x6, #6\n\tmov x7, #7\n\t"
        "blr x16\n\t"
        "adrp x9, _saved@PAGE\n\tadd x9, x9, _saved@PAGEOFF\n\t"
        "stp x19, x20, [x9]\n\tstp x21, x22, [x9, #16]\n\tstp x23, x24, [x9, #32]\n\t"
        "stp x25, x26, [x9, #48]\n\tstp x27, x28, [x9, #64]\n\t"
        "stp d8, d9, [x9, #80]\n\tstp d10, d11, [x9, #96]\n\t"
        "stp d12, d13, [x9, #112]\n\tstp d14, d15, [x9, #128]"
        : "+r"(x0), "+w"(d0)
        : "r"(x1), "r"(x16)
        : "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13", "x14",
          "x15", "x17", "x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26", "x27", "x28",
          "x30", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9", "d10", "d11", "d12",
          "d13", "d14", "d15", "d16", "d17", "d18", "d19", "d20", "d21", "d22", "d23", "d24",
          "d25", "d26", "d27", "d28", "d29", "d30", "d31", "memory", "cc");
    *result = d0;
    return x0;
}

/* The number of callee-saved registers that `name` did not restore. */
static int changed(const char *name) {
    int failures = 0;
    for (int i = 0; i < 10; i++) {
        if (saved[i] != (uint64_t)(19 + i)) {
            printf("x%d = %llu after %s\n", 19 + i, (unsigned long long)saved[i], name);
            failures++;
        }
    }
    for (int i = 0; i < 8; i++) {
        double d;
        __builtin_memcpy(&d, &saved[10 + i], sizeof d);
        if (d != 8 + i) {
            printf("d%d = %g after %s\n", 8 + i, d, name);
            failures++;
        }
    }
    return failures;
}

#define CHECK(cond)                        \
    do {                                   \
        if (!(cond)) {                     \
            printf("failed: %s\n", #cond); \
            failures++;                    \
        }                                  \
    } while (0)

int main(void) {
    int failures = 0;
    int64_t cells[2] = {100, 1000};
    double d = 0;

    CHECK(call_with_sentinels(p_args, (int64_t)cells, 0, 0, &d) == 1102);
    failures += changed("p_args");

    call_with_sentinels(p_wrap, (int64_t)cells, cells, 0, &d);
    CHECK(wrapped == 16);
    failures += changed("p_wrap");

    CHECK(call_with_sentinels(p_slot, 7, cells, 0, &d) == 149);
    failures += changed("p_slot");

    CHECK(call_with_sentinels(p_pinned, 7, cells, 0, &d) == 128);
    failures += changed("p_pinned");

    call_with_sentinels(p_float, 0, 0, 1.5, &d);
    CHECK(d == 4.5);
    failures += changed("p_float");

    CHECK(call_with_sentinels(p_wide, 9, cells, 0, &d) == 136);
    failures += changed("p_wide");
    return failures;
}
