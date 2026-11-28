#include "kernels.h"

/* Fold short, sparse state updates into a single counter. */
u32 count_status(const u8 *tags, usize n) {
    u32 result = 0;
    for (usize i = 0; i < n; ++i) {
        switch (tags[i]) {
        case 1: case 3: case 6: case 8: case 12:
            ++result;
            break;
        }
    }
    return result;
}
