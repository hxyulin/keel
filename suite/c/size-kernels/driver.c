#define _POSIX_C_SOURCE 200809L
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "kernels.h"

enum { LENGTH = 257 };
static u8 tags[LENGTH], next[LENGTH], digits[LENGTH], payload[48];
static u16 counts[256];
static u64 words[LENGTH];
static struct entry entries[LENGTH];
static volatile u64 sink;

static u32 invalid(u32 value) { return value ^ 0x8989u; }

static void require(int condition, const char *kernel) {
    if (!condition) {
        fprintf(stderr, "%s returned an unexpected result\n", kernel);
        exit(1);
    }
}

static void init(void) {
    for (usize i = 0; i < LENGTH; ++i) {
        tags[i] = (u8)(i * 19 + 41);
        next[i] = (u8)(i * 121 + 18);
        digits[i] = (u8)('0' + i % 10);
        words[i] = ~(u64)0;
        entries[i] = (struct entry){i + 1 < LENGTH ? &entries[i + 1] : NULL,
                                    (u32)i, (u16)(1u << (i % 16))};
    }
    words[LENGTH - 1] ^= (u64)1 << 63;
}

static void check(void) {
    const u32 state = 0xf1234567u;
    const u32 actions[] = {0, 0, 0, state + 1, state ^ 4, state * 3, state >> 1,
                           state + 1, state ^ 4, state * 3, state + 1,
                           state ^ 4, state * 3, state >> 1, 0};
    for (u32 tag = 0; tag < sizeof(actions) / sizeof(actions[0]); ++tag)
        require(parser_action(tag, state) == actions[tag], "parser_action");
    require(parser_action(~(u32)0, state) == 0, "parser_action");

    copy_payload(payload, tags + 1);
    require(!memcmp(payload, tags + 1, sizeof(payload)), "copy_payload");

    require(first_free(NULL, 0) == 0, "first_free");
    require(first_free(words, LENGTH - 1) == (LENGTH - 1) * 64, "first_free");
    require(first_free(words, LENGTH) == LENGTH * 64 - 1, "first_free");
    words[0] = ~(u64)1;
    require(first_free(words, LENGTH) == 0, "first_free");
    words[0] = ~(u64)0;

    u16 expected[256];
    memset(counts, 0xff, sizeof(counts));
    memcpy(expected, counts, sizeof(expected));
    u32 changed = 0;
    u32 status = 0;
    u32 prefix = 0;
    for (usize i = 0; i < LENGTH; ++i) {
        if (tags[i] != next[i]) {
            ++expected[next[i]];
            ++changed;
        }
        u8 tag = tags[i];
        status += tag == 1 || tag == 3 || tag == 6 || tag == 8 || tag == 12;
        if (i != 0) prefix = prefix * 10 + (u32)(digits[i - 1] - '0');
        require(token_prefix(digits, i, invalid) == prefix, "token_prefix");
        require(find_entry(entries, (u32)i, entries[i].flags) == &entries[i], "find_entry");
        require(find_entry(entries, (u32)i, (u16)~entries[i].flags) == NULL, "find_entry");
    }
    require(update_page(NULL, NULL, NULL, 0) == 0, "update_page");
    require(update_page(counts, tags, next, LENGTH) == changed, "update_page");
    require(!memcmp(expected, counts, sizeof(counts)), "update_page");
    require(count_status(NULL, 0) == 0, "count_status");
    require(count_status(tags, LENGTH) == status, "count_status");
    digits[3] = 0xff;
    require(token_prefix(digits, LENGTH, invalid) == invalid(12), "token_prefix");
    digits[3] = '3';
}

static u64 elapsed_ns(struct timespec start, struct timespec stop) {
    return (u64)(stop.tv_sec - start.tv_sec) * 1000000000u + stop.tv_nsec - start.tv_nsec;
}

/* The external calls and observable checksum keep the driver independent of
   kernel codegen. Each timed case uses the same inputs for every compiler. */
#define TIME(name, ...) do { \
    struct timespec start, stop; \
    u64 sum = 0; \
    if (clock_gettime(CLOCK_MONOTONIC, &start)) return 1; \
    for (usize i = 0; i < iterations; ++i) { __VA_ARGS__; } \
    if (clock_gettime(CLOCK_MONOTONIC, &stop)) return 1; \
    sink = sum; \
    printf("%s %llu %llu\n", #name, (unsigned long long)elapsed_ns(start, stop), \
           (unsigned long long)sum); \
} while (0)

int main(int argc, char **argv) {
    init();
    check();
    if (argc == 1) return 0;
    usize iterations = strtoul(argv[1], NULL, 10);
    TIME(parser_action, sum += parser_action((u32)i & 15, (u32)i));
    TIME(copy_payload, copy_payload(payload, tags + (i & 31)); sum += payload[i % sizeof(payload)]);
    TIME(first_free, sum += first_free(words, LENGTH - (i & 1)));
    TIME(update_page, sum += update_page(counts, tags, next, LENGTH); sum += counts[i & 255]);
    TIME(token_prefix, sum += token_prefix(digits, LENGTH - (i & 7), invalid));
    TIME(find_entry, sum += (u64)(find_entry(entries, (u32)(i % LENGTH), 0) - entries));
    TIME(count_status, sum += count_status(tags, LENGTH - (i & 7)));
    return 0;
}
