#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "codecs.h"
#include "khash.h"
#include "picohttpparser.h"
#include "zlib.h"

KHASH_DECLARE(counts, khint32_t, khint32_t)
BASE64_ENC_FUNCTION(plain);
BASE64_DEC_FUNCTION(plain);
char *utf8nvalid(const char *str, size_t n);

enum { BLOCKS = 8, BLOCK_SIZE = 4096 };

static char blocks[BLOCKS][BLOCK_SIZE];
static const uint32_t seed = UINT32_C(0x9e3779b9);

static uint32_t next_word(uint32_t *state) {
    uint32_t x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    return *state = x;
}

static char text_byte(uint32_t *state) {
    static const char alphabet[] = "abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789";
    return alphabet[next_word(state) % (sizeof(alphabet) - 1)];
}

static void require(int condition, const char *message) {
    if (!condition) {
        fprintf(stderr, "kernels: %s\n", message);
        exit(1);
    }
}

static uint64_t mix(uint64_t digest, uint64_t result) {
    return (digest ^ result) * UINT64_C(1099511628211);
}

static size_t scan_reference(const char *text, size_t len) {
    size_t i;
    for (i = 0; i < len; ++i)
        if (text[i] == '\n') return i;
    return len;
}

static uint64_t scan(unsigned rounds, int check) {
    const size_t len = check ? 53 : BLOCK_SIZE;
    uint32_t state = seed;
    uint64_t digest = 0;

    for (unsigned b = 0; b < BLOCKS; ++b) {
        for (size_t j = 0; j < len; ++j)
            blocks[b][j] = text_byte(&state);
        if (b % 2 == 0)
            blocks[b][len - 1 - next_word(&state) % (len / 4)] = '\n';
    }
    if (check) {
        require(memchr("", '\n', 0) == NULL, "scan empty");
        require(memchr("\n", '\n', 1) != NULL, "scan first byte");
    }

    for (unsigned i = 0; i < rounds; ++i) {
        unsigned start = (i / BLOCKS + i) % 8;
        const char *text = blocks[i % BLOCKS] + start;
        size_t size = len - start;
        const char *found = memchr(text, '\n', size);
        size_t offset = found ? (size_t)(found - text) : size;
        if (check)
            require(offset == scan_reference(text, size), "scan match offset");
        digest = mix(digest, offset);
    }
    return digest;
}

static uint32_t crc_reference(uint32_t crc, const unsigned char *data, size_t len) {
    crc = ~crc;
    for (size_t i = 0; i < len; ++i) {
        crc ^= data[i];
        for (unsigned bit = 0; bit < 8; ++bit)
            crc = (crc >> 1) ^ ((crc & 1) ? UINT32_C(0xedb88320) : 0);
    }
    return ~crc;
}

static uint64_t checksum(unsigned rounds, int check) {
    const size_t len = check ? 97 : BLOCK_SIZE;
    uint32_t state = seed;
    unsigned long crc = 0;

    for (unsigned b = 0; b < BLOCKS; ++b)
        for (size_t j = 0; j < len; ++j)
            blocks[b][j] = (char)(next_word(&state) >> 24);

    if (check)
        require(crc32_z(0, (const unsigned char *)"123456789", 9) == UINT32_C(0xcbf43926),
                "CRC-32 known value");

    for (unsigned i = 0; i < rounds; ++i) {
        const unsigned char *data = (const unsigned char *)blocks[i % BLOCKS];
        unsigned long next = crc32_z(crc, data, len);
        if (check)
            require(next == crc_reference((uint32_t)crc, data, len), "CRC-32 reference");
        crc = next;
    }
    return crc;
}

static uint64_t validate_utf8(unsigned rounds, int check) {
    static const char *const multibyte[] = {"\xc3\xa9", "\xe6\xbc\xa2", "\xf0\x9f\x8c\x8d"};
    const size_t len = check ? 73 : BLOCK_SIZE;
    uint32_t state = seed;
    uint64_t digest = 0;

    for (unsigned b = 0; b < BLOCKS; ++b) {
        size_t j = 0;
        while (j < len) {
            uint32_t word = next_word(&state);
            if ((word & 7) == 0 && len - j > 4) {
                size_t kind = (word >> 8) % 3;
                memcpy(blocks[b] + j, multibyte[kind], kind + 2);
                j += kind + 2;
            } else {
                blocks[b][j++] = text_byte(&state);
            }
        }
        if (b % 2 != 0)
            blocks[b][len - 1] = '\xc2';
    }

    if (check) {
        const char invalid[] = "caf\xc0\xaf";
        require(utf8nvalid("", 0) == NULL, "UTF-8 empty");
        require(utf8nvalid(invalid, sizeof(invalid) - 1) == invalid + 3, "UTF-8 overlong sequence");
    }

    for (unsigned i = 0; i < rounds; ++i) {
        unsigned b = i % BLOCKS;
        const char *text = blocks[b];
        const char *invalid = utf8nvalid(text, len);
        size_t offset = invalid ? (size_t)(invalid - text) : len;
        if (check)
            require(offset == len - (b % 2 != 0), "UTF-8 invalid byte offset");
        digest = mix(digest, offset);
    }
    return digest;
}

static uint64_t base64(unsigned rounds, int check) {
    enum { RAW_SIZE = 3072 };
    const size_t len = check ? 57 : RAW_SIZE;
    char encoded[RAW_SIZE * 4 / 3];
    char decoded[RAW_SIZE];
    uint32_t state = seed;
    uint64_t digest = 0;

    for (unsigned b = 0; b < BLOCKS; ++b)
        for (size_t j = 0; j < len; ++j)
            blocks[b][j] = (char)(next_word(&state) >> 24);

    if (check) {
        struct base64_state encoder = {0};
        size_t size;
        base64_stream_encode_plain(&encoder, "foobar", 6, encoded, &size);
        require(size == 8 && memcmp(encoded, "Zm9vYmFy", size) == 0, "Base64 known value");
    }

    for (unsigned i = 0; i < rounds; ++i) {
        const char *data = blocks[i % BLOCKS];
        struct base64_state encoder = {0}, decoder = {0};
        size_t encoded_size, decoded_size;
        base64_stream_encode_plain(&encoder, data, len, encoded, &encoded_size);
        require(encoded_size == len * 4 / 3, "Base64 encoded length");
        int ok = base64_stream_decode_plain(&decoder, encoded, encoded_size, decoded, &decoded_size);
        require(ok == 1 && decoded_size == len, "Base64 decoded length");
        if (check)
            require(memcmp(data, decoded, len) == 0, "Base64 round trip");
        digest = mix(digest, (unsigned char)encoded[i % encoded_size]);
        digest = mix(digest, (unsigned char)decoded[i % decoded_size]);
    }
    return digest;
}

static uint64_t http(unsigned rounds, int check) {
    static const char prefix[] = "/api/v1/items/";
    const size_t id_offset = sizeof(prefix) - 1;
    char requests[32][512];
    unsigned ids[32];
    size_t lengths[32];
    unsigned request_count = check ? 4 : 32;
    uint32_t state = seed;
    uint64_t digest = 0;

    for (unsigned b = 0; b < request_count; ++b) {
        ids[b] = next_word(&state);
        int len = snprintf(requests[b], sizeof(requests[b]),
                           "GET %s%08x?view=summary HTTP/1.1\r\n"
                           "Host: api.example.test\r\n"
                           "User-Agent: ExampleClient/2.4 (HTTP benchmark)\r\n"
                           "Accept: application/json, text/plain;q=0.5\r\n"
                           "Cookie: session=%08x%08x; language=en; theme=light\r\n"
                           "Cache-Control: max-age=0\r\n"
                           "\r\n",
                           prefix, ids[b], ids[b], ids[b] ^ UINT32_C(0xad2ef97b));
        require(len > 0 && (size_t)len < sizeof(requests[b]), "HTTP request preparation");
        lengths[b] = (size_t)len;
    }

    for (unsigned i = 0; i < rounds; ++i) {
        unsigned b = i % request_count;
        struct phr_header headers[8];
        const char *method, *path;
        size_t method_len, path_len, header_count = sizeof(headers) / sizeof(headers[0]);
        int minor;
        int used = phr_parse_request(requests[b], lengths[b], &method, &method_len, &path,
                                     &path_len, &minor, headers, &header_count, 0);
        require(used == (int)lengths[b] && header_count == 5 && path_len >= id_offset + 8,
                "HTTP request parse");
        digest = mix(digest, (unsigned)used);
        digest = mix(digest, (unsigned char)path[id_offset + i % 8]);
        digest = mix(digest, headers[3].value_len);
        if (check) {
            char expected_path[48];
            int expected_len = snprintf(expected_path, sizeof(expected_path),
                                        "%s%08x?view=summary", prefix, ids[b]);
            require(minor == 1 && method_len == 3 && memcmp(method, "GET", 3) == 0,
                    "HTTP method and version");
            require(path_len == (size_t)expected_len && memcmp(path, expected_path, path_len) == 0,
                    "HTTP request path");
            require(headers[0].name_len == 4 && memcmp(headers[0].name, "Host", 4) == 0 &&
                    headers[0].value_len == 16 && memcmp(headers[0].value, "api.example.test", 16) == 0,
                    "HTTP Host header");
            header_count = sizeof(headers) / sizeof(headers[0]);
            require(phr_parse_request(requests[b], lengths[b] - 1, &method, &method_len, &path,
                                      &path_len, &minor, headers, &header_count, 0) == -2,
                    "HTTP truncated request");
        }
    }
    return digest;
}

static uint64_t count(unsigned rounds, int check) {
    enum { UNIQUE_KEYS = 384, BATCH_SIZE = 4096 };
    khint32_t keys[UNIQUE_KEYS], batch[BATCH_SIZE];
    unsigned frequency[UNIQUE_KEYS] = {0};
    unsigned unique = check ? 16 : UNIQUE_KEYS;
    unsigned size = check ? 64 : BATCH_SIZE;
    uint32_t state = seed;
    uint64_t digest = 0, total = 0;
    khash_t(counts) *table = kh_init(counts);
    require(table != NULL && kh_resize(counts, table, unique * 2) == 0, "count table allocation");

    for (unsigned i = 0; i < unique; ++i)
        keys[i] = (i << 23) | (next_word(&state) & UINT32_C(0x7fffff));
    for (unsigned i = 0; i < size; ++i) {
        unsigned id = next_word(&state) % unique;
        batch[i] = keys[id];
        if (check) ++frequency[id];
    }

    for (unsigned r = 0; r < rounds; ++r) {
        for (unsigned i = 0; i < size; ++i) {
            int added;
            khint_t slot = kh_put(counts, table, batch[i], &added);
            /* The reservation covers every distinct key without resizing. */
            if (added) kh_value(table, slot) = 0;
            ++kh_value(table, slot);
        }
    }

    for (unsigned i = 0; i < unique; ++i) {
        khint_t slot = kh_get(counts, table, keys[i]);
        unsigned value = slot == kh_end(table) ? 0 : kh_value(table, slot);
        if (check)
            require(value == frequency[i] * rounds, "count key frequency");
        total += value;
        digest = mix(digest, value);
    }
    require(total == (uint64_t)rounds * size, "count total frequency");
    kh_destroy(counts, table);
    return digest;
}

static const struct {
    const char *name;
    uint64_t (*run)(unsigned rounds, int check);
    unsigned rounds;
} kernels[] = {
    {"scan", scan, 2000000},
    {"crc32", checksum, 48000},
    {"utf8", validate_utf8, 125000},
    {"base64", base64, 255000},
    {"http", http, 4500000},
    {"count", count, 25000},
};

int main(int argc, char **argv) {
    if (argc == 2) {
        int check = strcmp(argv[1], "test") == 0;
        int matched = 0;
        for (size_t i = 0; i < sizeof(kernels) / sizeof(kernels[0]); ++i) {
            if (check || strcmp(argv[1], kernels[i].name) == 0) {
                unsigned rounds = check ? 2 * BLOCKS : kernels[i].rounds;
                uint64_t digest = kernels[i].run(rounds, check);
                printf("%s rounds=%u digest=%016llx\n", kernels[i].name, rounds,
                       (unsigned long long)digest);
                matched = 1;
            }
        }
        if (matched) return 0;
    }

    fprintf(stderr, "usage: %s test|scan|crc32|utf8|base64|http|count\n", argv[0]);
    return 2;
}
