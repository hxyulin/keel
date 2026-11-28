#include "kernels.h"

/* Traverse a list of compact records while checking two independent fields. */
const struct entry *find_entry(const struct entry *entry, u32 key, u16 flags) {
    for (; entry; entry = entry->next) {
        if (entry->key == key && (entry->flags & flags) == flags)
            return entry;
    }
    return 0;
}
