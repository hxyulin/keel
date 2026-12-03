// Bit-field layout, storage units and promotion.
#include <stdio.h>
#include <string.h>

struct padded { char a; int : 8; };
struct padded_long { unsigned long : 32; signed char m; };
struct aligned_low { unsigned short m0; int m1 : 10 __attribute__((aligned(1))); };
struct aligned_mid { char a; unsigned long b : 13 __attribute__((aligned(2))); };
struct aligned_high { char a; int b : 3 __attribute__((aligned(8))); };
#pragma pack(push, 4)
struct __attribute__((packed)) packed_in_pragma { char a : 8; int b : 23; };
#pragma pack(pop)
struct shared { char a; int b : 8; char c; unsigned d : 12; unsigned e : 3; char f; };
struct split { int a : 8; char : 0; int b : 8; };
struct flexible { int n : 8; char data[]; };
struct wide { __int128 a : 100; unsigned __int128 b : 28; };
struct unsigned_fields { unsigned a : 3; unsigned b : 32; } fields = { 5, 7 };

__attribute__((noinline)) static void store(struct shared *s, int v) {
    s->b = v;
    s->d = v;
    s->e = v;
}

int main(int argc, char **argv) {
    (void)argv;
    printf("%zu %zu %zu %zu %zu %zu\n", sizeof(struct padded), sizeof(struct padded_long),
           sizeof(struct aligned_low), sizeof(struct aligned_mid), sizeof(struct aligned_high),
           sizeof(struct packed_in_pragma));
    printf("%zu %zu %zu\n", _Alignof(struct padded), _Alignof(struct padded_long),
           _Alignof(struct packed_in_pragma));

    struct shared s;
    memset(&s, 0x5a, sizeof s);
    store(&s, -3);
    for (size_t i = 0; i < sizeof s; i++)
        printf("%02x", ((unsigned char *)&s)[i]);
    printf(" %d %u %u\n", s.b, s.d, s.e);
    struct split p = { 1, 2 };
    p.a = -1;
    p.b--;
    printf("%d %d\n", p.a, p.b);
    union { struct flexible f; char bytes[8]; } u = { .bytes = "abcdefg" };
    u.f.n = 'x';
    printf("%s\n", u.bytes);

    struct wide w;
    w.b = 5;
    w.a = -7;
    printf("%d %lld\n", (int)w.b, (long long)w.a);
    w.b = -1;
    w.a >>= 1;
    printf("%x %lld\n", (unsigned)w.b, (long long)w.a);

    // The operands of `?:` are promoted before the usual conversions.
    long other = argc > 5 ? fields.a : -1;
    printf("%d %ld %d\n", (argc > 5 ? fields.a : -1) < 0, other,
           (argc > 5 ? fields.b : -1) < 0);
    fields.a = 0;
    long elvis = fields.a ?: -1;
    printf("%ld\n", elvis);
    return 0;
}
