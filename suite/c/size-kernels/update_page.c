#include "kernels.h"

/* Update per-page counts only when a slot changes state. */
u32 update_page(u16 *counts, const u8 *old, const u8 *next, usize n) {
    u32 changed = 0;
    for (usize i = 0; i < n; ++i) {
        if (old[i] != next[i]) {
            ++counts[next[i]];
            ++changed;
        }
    }
    return changed;
}
