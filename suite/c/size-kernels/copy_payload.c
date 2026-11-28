#include "kernels.h"

/* Copy a fixed-size parser payload between two non-overlapping slots. */
void copy_payload(u8 *dst, const u8 *src) {
    __builtin_memcpy(dst, src, 48);
}
