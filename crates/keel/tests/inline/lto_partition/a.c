typedef int (*Fn)(int);

/* One address and one body for a small static function that both files use. */
static int twice(int x) { return x * 2; }
Fn twice_from_a(void) { return twice; }
int is_twice(Fn f) { return f == twice; }

static const char *literal(void) { return "one literal"; }
const char *literal_from_a(void) { return literal(); }
const char *shared_literal(void) { return literal(); }

int next(void) { static int count; return ++count; }
int next_from_a(void) { return next(); }

static const int table[4] = {3, 5, 7, 11};
const int *table_from_a(void) { return table; }
int entry(unsigned i) { return table[i & 3]; }

int trace[8], traced;
static void note(int x) { trace[traced++] = x; }
void note_from(int x) { note(x); }
__attribute__((constructor)) static void first(void) { note(1); }
__attribute__((constructor)) static void second(void) { note(2); }

_Thread_local int per_thread = 40;
static _Thread_local int private_per_thread = 1;
int *per_thread_from_a(void) { return &per_thread; }
int bump(void) { return ++per_thread; }
static int bump_private(void) { return ++private_per_thread; }
int private_from_a(void) { return bump_private(); }
int private_again(void) { return bump_private(); }

/* Out of line, as `picked_in_b` is in the other file, and used from two
   files, so each unit takes the address of `twice` itself. */
__attribute__((noinline)) Fn picked_in_a(int x) { trace[7] = twice(x); return twice; }
Fn picked_in_b(int);
int picks_agree_in_a(void) { return picked_in_a(1) == picked_in_b(2); }

/* The other file has the strong definition of the first one. */
__attribute__((weak)) int replaced(void) { return 1; }
__attribute__((weak)) int kept(void) { return 5; }
__attribute__((weak)) int weak_data = 6;
/* Mach-O needs a library that may define it. */
#ifdef __APPLE__
#define absent 0
#else
extern int absent(void) __attribute__((weak));
#endif
int weak_sum(void) { return replaced() * 100 + kept() * 10 + weak_data + (absent ? 1000 : 0); }

__attribute__((visibility("hidden"))) int hidden_value = 9;
__attribute__((visibility("hidden"))) int hidden(void) { return hidden_value; }

/* Labels as values, in a table that belongs to one body. */
static int interpret(const unsigned char *code, int x) {
    static const void *const ops[] = {&&stop, &&add, &&dbl};
    goto *ops[*code];
add: x += 1; goto *ops[*++code];
dbl: x *= 2; goto *ops[*++code];
stop: return x;
}
int run_a(int x) { return interpret((const unsigned char *)"\1\2\1", x); }
int run_b(int x) { return interpret((const unsigned char *)"\2\2", x); }

/* A table that the linker collects, in definition order. */
#ifdef __APPLE__
#define ROW __attribute__((section("__DATA,keel_rows"), used))
#else
#define ROW __attribute__((section("keel_rows"), used))
#endif
ROW static int row_1 = 10;
ROW static int row_2 = 20;
int *rows(void) { return &row_1; }
int row_2_from_a(void) { return row_2; }
