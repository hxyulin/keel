typedef int (*Fn)(int);
Fn twice_from_a(void);
int is_twice(Fn);
const char *shared_literal(void);
int next(void), entry(unsigned), bump(void);
const int *table_from_a(void);
void note_from(int);
extern int trace[8], traced;
extern _Thread_local int per_thread;

/* The same names as in the other file, for other things. */
static int twice(int x) { return x * 3; }
static int table[2] = {100, 200};
int own_statics(void) { return twice(table[0]) + table[1]++; }

Fn twice_from_b(void) { return twice_from_a(); }
int same_function(void) { return is_twice(twice_from_a()) && twice_from_b()(4) == 8; }
const char *literal_from_b(void) { return shared_literal(); }
int next_from_b(void) { return next(); }
int entries(void) { return entry(0) + entry(1) + entry(2) + entry(3); }
const int *table_from_b(void) { return table_from_a(); }
int *per_thread_from_b(void) { bump(); return &per_thread; }

Fn picked_in_a(int);
__attribute__((noinline)) Fn picked_in_b(int x) { note_from(x); traced--; return twice_from_a(); }
int picks_agree_in_b(void) { return picked_in_a(3) == picked_in_b(4); }

__attribute__((constructor)) static void third(void) { note_from(3); }

int replaced(void) { return 2; }
extern int hidden(void) __attribute__((visibility("hidden")));
int hidden_from_b(void) { return hidden(); }
