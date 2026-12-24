// Structs of two words in every place the C ABI puts them. The test compiles
// the two halves with different compilers and links them together.
typedef struct { long a, b; } P;
typedef struct { void *p; int n; } S;
typedef struct { double d; long n; } M;
typedef struct { long a, b, c; } B;
typedef P (*fn)(P, long, P);

#define SUM(p) ((p).a * 31 + (p).b)
P first(P a, P b, P c);
P last(int i, long j, P a, char k, P b, P c, P d);
long after(P a, long b, long c, long d, P e, long f, P g, long h);
long mixed(double x, P a, M m, S s, B b, P c, double y);
P apply(fn f, P a, int depth);
P swap(P a, long k, P b);
P change(P a, P *out);
long all(long seed);

#ifdef CALLEE
P first(P a, P b, P c) { P r = {SUM(a) + SUM(b), SUM(c)}; return r; }
P last(int i, long j, P a, char k, P b, P c, P d) {
  P r = {i + j * 3 + SUM(a) + k, SUM(b) - SUM(c) * 7 + SUM(d)};
  return r;
}
long after(P a, long b, long c, long d, P e, long f, P g, long h) {
  return SUM(a) + b * 2 + c * 3 + d * 5 + SUM(e) * 7 + f * 11 + SUM(g) * 13 + h * 17;
}
long mixed(double x, P a, M m, S s, B b, P c, double y) {
  return (long)(x * 2) + SUM(a) + (long)m.d + m.n * 3 + *(int *)s.p * 5 + s.n * 7 + b.a + b.b * 2 +
         b.c * 3 + SUM(c) * 11 + (long)y;
}
P apply(fn f, P a, int depth) {
  if (depth == 0) return f(a, depth, a);
  P r = apply(f, f(a, depth, a), depth - 1);
  r.a += depth;
  return r;
}
P change(P a, P *out) { a.a += 5; *out = a; a.b ^= 9; return a; }
#else
P swap(P a, long k, P b) { P r = {a.b + k, b.a - k}; return r; }
long all(long n) {
  int word = (int)n + 1;
  P a = {n, n + 1}, b = {n * 2, -n}, c = {~n, 77}, d = {n << 3, n >> 1};
  S s = {&word, 12};
  M m = {4.0, n - 9};
  B big = {n, 5, n + 6};
  P x = first(a, b, c), y = last(1, n, a, 'k', b, c, d);
  long t = SUM(x) + SUM(y) * 3;
  t += after(a, 1, n, 3, b, 4, c, 5) * 5;
  t += mixed(1.5, a, m, s, big, d, 2.0) * 7;
  P z = apply(swap, d, 3);
  t += SUM(z) * 11;
  P w = change(a, &b);
  return t + SUM(w) * 13 + SUM(a) * 17 + SUM(b) * 19;
}
#endif
