#include "kernels.h"

/* A parser state dispatch with repeated actions, as in generated parsers. */
u32 parser_action(u32 tag, u32 state) {
    if (tag == 3 || tag == 7 || tag == 10)
        return state + 1;
    if (tag == 4 || tag == 8 || tag == 11)
        return state ^ 4;
    if (tag == 5 || tag == 9 || tag == 12)
        return state * 3;
    if (tag == 6 || tag == 13)
        return state >> 1;
    return 0;
}
