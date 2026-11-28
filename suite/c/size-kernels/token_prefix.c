#include "kernels.h"

/* Keep a short loop on the common path and hand invalid tokens to a callback. */
u32 token_prefix(const u8 *data, usize n, u32 (*invalid)(u32)) {
    u32 result = 0;
    for (usize i = 0; i < n; ++i) {
        u32 digit = (u32)data[i] - '0';
        if (digit > 9)
            return invalid(result);
        result = result * 10 + digit;
    }
    return result;
}
