#include <cstdio>
#include <stdexcept>

extern "C" {
#include "clobber.h"
}

extern "C" int k_catch(int x);
extern "C" int k_cleanup(int x);
extern "C" int k_two(int a, int b, int c);
extern "C" int k_slot_pad(int x);
extern "C" int k_restore(int x);
extern "C" int k_edges(int a, int b);
extern "C" int k_swap(int a, int b);
extern "C" double k_kinds(int x, double y);
extern "C" int k_rotate(int x, int rotations);
extern "C" int cleanups;

/* Clobbers every caller-saved register first, as any call may, so keel
   values live across an invoke must be in callee-saved ones. */
extern "C" int c_may_throw(int x) {
    clobber();
    if (x < 0) throw -x;
    if (x == 1000) throw std::logic_error("not an int");
    return 2 * x;
}

#ifdef KEEL_TEST_PERSONALITY
#include <unwind.h>
/* The C++ personality under another name, as a front end with its own
   runtime has one. The keel functions name it in place of the C++ one. */
extern "C" _Unwind_Reason_Code __gxx_personality_v0(int, _Unwind_Action, uint64_t,
    struct _Unwind_Exception *, struct _Unwind_Context *);
extern "C" _Unwind_Reason_Code keel_test_personality(int version, _Unwind_Action actions,
    uint64_t exception_class, struct _Unwind_Exception *exception,
    struct _Unwind_Context *context) {
    return __gxx_personality_v0(version, actions, exception_class, exception, context);
}
#endif

static int failures;

static void check(const char *what, int got, int want) {
    if (got != want) {
        printf("%s = %d, want %d\n", what, got, want);
        failures++;
    }
}

struct InvokeBig { long a, b, c; };
struct InvokePair { long a, b; };
extern "C" long k_invoke_storage(InvokePair *, InvokeBig *, int);
extern "C" InvokePair c_invoke_storage(long a, long b, long c, long d,
    long e, long f, long g, long h, InvokeBig copy, int mode, long *guard) {
    long sum = a + b + c + d + e + f + g + h + copy.a + copy.b + copy.c;
    check("invoke guard", *guard, 1234);
    volatile long *private_copy = &copy.a;
    *private_copy = 999;
    clobber();
    if (mode) throw 42;
    return {sum, *guard};
}

/* The parameters of k_rotate's landing pad after `rotations` trips round
   its loop, folded as the pad folds them. */
static int rotated(int x, int rotations) {
    int fold = 0;
    for (int i = 11; i >= 0; i--)
        fold = fold * 3 + x + 3 * ((i + rotations) % 12);
    return fold;
}

int main() {
    check("k_catch(5)", k_catch(5), 11);
    check("k_catch(-3)", k_catch(-3), 3 + 1000 + (-3 + 7));
    check("k_catch(1000)", k_catch(1000), -1);

    check("k_cleanup(4)", k_cleanup(4), 8);
    try {
        k_cleanup(-9);
        check("k_cleanup(-9) returned", 1, 0);
    } catch (int e) {
        check("k_cleanup(-9) threw", e, 9);
    }
    check("cleanups", cleanups, -9 + 100);

    check("k_two(1, 2, 3)", k_two(1, 2, 3), 2 + 4 + 6);
    check("k_two(-1, 2, 3)", k_two(-1, 2, 3), 100);
    check("k_two(1, 2, -3)", k_two(1, 2, -3), 200);
    try {
        k_two(1, -2, 3);
        check("k_two(1, -2, 3) returned", 1, 0);
    } catch (int e) {
        check("k_two(1, -2, 3) threw", e, 2);
    }
    InvokeBig input{10, 20, 30};
    InvokePair output{0, 0};
    check("invoke storage normal", k_invoke_storage(&output, &input, 0), 1234);
    check("invoke aggregate result", output.a, 96);
    check("invoke aggregate guard", output.b, 1234);
    check("invoke storage throws", k_invoke_storage(&output, &input, 1), 1234);
    check("invoke private copy", input.a, 10);
    check("k_slot_pad(4)", k_slot_pad(4), 8);
    check("k_slot_pad(-5)", k_slot_pad(-5), -5 + 99);
    check("k_restore(5)", k_restore(5), 10 + 5 + 16 + 18 + 40);
    check("k_restore(-5)", k_restore(-5), 995 + 1995 + 2995 - 5);
    check("k_edges(3, -2)", k_edges(3, -2), 6 * 1000 + 1);
    check("k_edges(-3, -2)", k_edges(-3, -2), -(-5 * 100000 + -3));
    check("k_edges(3, 4)", k_edges(3, 4), -1 * 1000 + 8);
    check("k_edges(3, 1000)", k_edges(3, 1000), -(1000 * 100000 + -997));
    check("k_swap(0, 7)", k_swap(0, 7), 7000007);
    check("k_swap(1, 7)", k_swap(1, 7), 1070700);
    check("k_swap(2, 7)", k_swap(2, 7), 7020202);
    check("k_swap(3, 7)", k_swap(3, 7), 3070702);
    check("4 * k_kinds(4, 1.25)", (int)(4 * k_kinds(4, 1.25)), 4 * 85 + 7);
    check("4 * k_kinds(-4, 1.25)", (int)(4 * k_kinds(-4, 1.25)), 14 + 4 * 77 - 5);
    for (int rotations = 0; rotations < 14; rotations += 4)
        check("k_rotate", k_rotate(5, rotations), rotated(5, rotations));
    check("k_rotate(5, 13)", k_rotate(5, 13), rotated(5, 13));
    /* An exit status is taken mod 256. */
    return failures != 0;
}
