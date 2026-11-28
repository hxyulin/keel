/* Use target-defined integer types to avoid a cross-target sysroot. */
typedef __UINT8_TYPE__ u8;
typedef __UINT16_TYPE__ u16;
typedef __UINT32_TYPE__ u32;
typedef __UINT64_TYPE__ u64;
typedef __SIZE_TYPE__ usize;

u32 parser_action(u32 tag, u32 state);
void copy_payload(u8 *dst, const u8 *src);
usize first_free(const u64 *words, usize n);
u32 update_page(u16 *counts, const u8 *old, const u8 *next, usize n);
u32 token_prefix(const u8 *data, usize n, u32 (*invalid)(u32));
struct entry {
    struct entry *next;
    u32 key;
    u16 flags;
};
const struct entry *find_entry(const struct entry *entry, u32 key, u16 flags);
u32 count_status(const u8 *tags, usize n);
