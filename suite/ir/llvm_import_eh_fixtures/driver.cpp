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
static int cleaned, last;
extern "C" void eh_cleanup(int x) noexcept { ++cleaned; last = x; }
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
    ++cases;
  }
  std::printf("EH: %d independently asserted inputs\n", cases);
}
