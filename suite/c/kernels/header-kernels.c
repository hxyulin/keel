/* Give the header-only kernels their own translation unit. */
#include "khash.h"

/* Keel defines __clang__ but has no diagnostic-warning feature query. */
#ifndef __has_warning
#define __has_warning(warning) 0
#endif
#include "utf8.h"

KHASH_INIT2(counts, , khint32_t, khint32_t, 1, kh_int_hash_func, kh_int_hash_equal)
