typedef int (*Fn)(int);
Fn twice_from_a(void), twice_from_b(void), picked_in_a(int), picked_in_b(int);
int is_twice(Fn), same_function(void), picks_agree_in_a(void), picks_agree_in_b(void);
const char *literal_from_a(void), *literal_from_b(void), *shared_literal(void);
int next(void), next_from_a(void), next_from_b(void), entries(void), bump(void);
int private_from_a(void), private_again(void), own_statics(void), weak_sum(void);
int hidden_from_b(void), run_a(int), run_b(int), row_2_from_a(void);
int *rows(void);
const int *table_from_a(void), *table_from_b(void);
int *per_thread_from_a(void), *per_thread_from_b(void);
extern int trace[8], traced;
void _Exit(int);

/* Destructors run in reverse order, after the status is known. */
static int stops;
__attribute__((destructor)) static void last_stop(void) { if (stops != 1) _Exit(30); }
__attribute__((destructor)) static void first_stop(void) { stops++; }

int main(void) {
    if (twice_from_a() != twice_from_b() || !is_twice(twice_from_b())) return 1;
    if (!same_function()) return 2;
    if (literal_from_a() != literal_from_b()) return 3;
    if (literal_from_a() != shared_literal()) return 4;
    if (next() != 1 || next_from_a() != 2 || next_from_b() != 3 || next() != 4) return 5;
    if (entries() != 26 || table_from_a() != table_from_b()) return 6;
    if (traced != 3 || trace[0] != 1 || trace[1] != 2 || trace[2] != 3) return 7;
    if (per_thread_from_a() != per_thread_from_b() || bump() != 42) return 8;
    if (!picks_agree_in_a() || !picks_agree_in_b()) return 9;
    if (picked_in_a(5) != picked_in_b(6) || !is_twice(picked_in_b(7))) return 10;
    if (private_from_a() != 2 || private_again() != 3) return 11;
    if (own_statics() != 500 || own_statics() != 501) return 12;
    if (weak_sum() != 256) return 13;
    if (hidden_from_b() != 9) return 14;
    if (run_a(4) != 11 || run_b(4) != 16) return 15;
    if (rows()[0] != 10 || rows()[1] != 20 || row_2_from_a() != 20) return 16;
    return 0;
}
