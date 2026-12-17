#include <cassert>
#include <cstdio>
#include <initializer_list>
extern "C" int eh_catches(int);
extern "C" int eh_typed(int);
extern "C" int eh_cleaned(int);
extern "C" int eh_rethrow(int);
extern "C" int eh_edges(int, int);
extern "C" int eh_count(int);
extern "C" int eh_loop(int);
extern "C" int eh_pass(int);
extern "C" int eh_outer(int);
extern "C" int eh_mixed(int);
extern "C" int eh_nested(int);
extern "C" int eh_spin(int);
extern "C" int eh_retry(int);
extern "C" int eh_carry(int);
extern "C" int eh_select(int);
static int cleaned, last, before_last;
extern "C" void eh_cleanup(int x) noexcept { ++cleaned; before_last = last; last = x; }
extern "C" int eh_throw(int x) {
  if (x < 0) throw -x;
  if (x == 1000) throw 42.5;
  return x * 2;
}
static int observed(int (*f)(int), int x) {
  try { return f(x); }
  catch (int n) { assert(n == -x && x < 0); return -701; }
  catch (double n) { assert(n == 42.5 && x == 1000); return -702; }
}
// What eh_throw does: its result, or the code for what it throws.
static bool throws(int x) { return x < 0 || x == 1000; }
static int thrown(int x) { return x < 0 ? -100000 + x : -702; }
static int escaped(int (*f)(int), int x) {
  try { return f(x); }
  catch (int n) { return -100000 - n; }
  catch (double n) { assert(n == 42.5); return -702; }
}
// eh_step(acc, v): one of two calls of eh_throw.
static int step_argument(int v) { return v & 1 ? v : v - 3; }
static int step(int acc, int v) { return v & 1 ? acc + 2 * v : acc ^ (2 * (v - 3)); }
static int count_model(int x) {
  int acc = 7;
  for (int i = 0; i < 4; ++i) {
    if (throws(x + i)) return acc + i * 1000 + 100000;
    acc += 2 * (x + i);
  }
  return acc;
}
static int loop_model(int x) {
  int acc = 7;
  for (int i = 0; i < 4; ++i) {
    if (throws(step_argument(x + i))) return acc + i * 1000 + 100000;
    acc = step(acc, x + i);
  }
  return acc;
}
static int pass_model(int x) {
  if (throws(step_argument(x))) return thrown(step_argument(x));
  int a = step(5, x);
  return throws(a) ? -9 : 2 * a;
}
// The loop of eh_spin ends at the first argument that throws.
static int spin_model(int x) {
  int sum = 0;
  for (int n = 0;; ++n) {
    sum += n * x;
    if (throws(x - n)) return (n + 1) * 100 + sum;
  }
}
// The pad of eh_retry adds 1000, reports the next index and continues.
static int retry_model(int x, int *pads, int *reported) {
  int acc = 7;
  *pads = *reported = 0;
  for (int i = 0; i < 6; ++i) {
    acc += x + i;
    if (throws(x + i)) { acc += 1000; ++*pads; *reported = i + 1; }
  }
  return acc;
}
static int carry_model(int x) {
  if (throws(x)) return -1;
  int first = 2 * x, sum = x;
  for (int n = 0; n < 3; ++n) {
    sum += first + n;
    if (throws(first - 20 + n)) return sum + (n + 1) * 10000 + 500;
  }
  return sum;
}
// eh_select catches what its own invoke throws. eh_pick catches an int and
// cleans up and resumes for a double, which then leaves eh_select.
static int select_model(int x) {
  if (throws(x + 1)) return x + 1 < 0 ? 3333 : 2222;
  if (x < 0) return 2 * (x + 1) + 111;
  if (x == 1000) return -702;
  return 2 * (x + 1) + 2 * x;
}
int main() {
  int cases = 0;
  for (int x = -128; x <= 1001; ++x) {
    assert(eh_catches(x) == (x < 0 ? -x + 101 : x == 1000 ? -303 : 2*x + 3));
    assert(observed(eh_typed, x) == (x < 0 ? -x + 201 : x == 1000 ? -702 : 2*x + 5));
    cleaned = 0; last = 0;
    assert(observed(eh_cleaned, x) == (x < 0 ? -701 : x == 1000 ? -702 : 2*x + 7));
    assert(cleaned == 1 && last == x);
    cleaned = 0; last = 0;
    assert(observed(eh_rethrow, x) == (x < 0 ? -701 : x == 1000 ? -702 : 2*x + 9));
    assert(cleaned == (x < 0 ? 1 : 0));
    if (x < 0) assert(last == x);
    for (int side = 0; side <= 1; ++side) {
      // Distinct PHIs on both invoke edges; invoke result is a normal PHI input.
      int base = side ? 23 : 11;
      int expected = x < 0 || x == 1000 ? (x ^ base) + 100 : 2*x + base;
      int got = eh_edges(x, side);
      if (got != expected) std::fprintf(stderr, "edges x=%d side=%d got=%d expected=%d\n", x, side, got, expected);
      assert(got == expected);
    }
    // Each pad sees the locals of the iteration that threw.
    assert(eh_count(x) == count_model(x));
    assert(eh_loop(x) == loop_model(x));
    // An exception from the plain call leaves eh_pass; its pad catches only its invoke.
    assert(escaped(eh_pass, x) == pass_model(x));
    for (auto f : {eh_outer, eh_mixed}) {
      cleaned = 0; last = 0;
      assert(escaped(f, x) == (throws(x) ? thrown(x) : 2 * x + (f == eh_outer ? 13 : 2)));
      assert(cleaned == (throws(x) ? 1 : 0));
      if (throws(x)) assert(last == x);
    }
    // The callee's cleanup runs first, with its argument, then the caller's.
    cleaned = 0; last = 0;
    int second = x - 7;
    assert(escaped(eh_nested, x) ==
           (throws(x) ? thrown(x) : throws(second) ? thrown(second) : 2 * x + 2 * second));
    assert(cleaned == (throws(x) || throws(second) ? 2 : 0));
    if (throws(x)) assert(before_last == x && last == 5000);
    else if (throws(second)) assert(before_last == second && last == 2 * x);
    assert(eh_spin(x) == spin_model(x));
    int pads, reported;
    cleaned = 0; last = 0;
    assert(eh_retry(x) == retry_model(x, &pads, &reported));
    assert(cleaned == pads && last == reported);
    assert(eh_carry(x) == carry_model(x));
    cleaned = 0; last = 0;
    assert(escaped(eh_select, x) == select_model(x));
    assert(cleaned == (x == 1000 ? 1 : 0));
    if (x == 1000) assert(last == x);
    ++cases;
  }
  std::printf("EH: %d independently asserted inputs\n", cases);
}
