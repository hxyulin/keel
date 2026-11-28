#include "kernels.h"

/* Find the first word with a free bit in an allocation bitmap. */
usize first_free(const u64 *words, usize n) {
    for (usize i = 0; i < n; ++i) {
        u64 free_bits = ~words[i];
        if (free_bits)
            return i * 64 + (usize)__builtin_ctzll(free_bits);
    }
    return n * 64;
}
