typedef struct { double x, y; } D2;
typedef struct { float x, y, z; } F3;
typedef struct { float x, y; } F2;
typedef union { struct { float f; int i; }; } M;
D2 add(D2, D2);
float mix(F3, M);
F2 swap(F2);
float call_mix(float, int);
double call_add(double);

D2 c_add(D2 a, D2 b) { return (D2){a.x + b.x, a.y * b.y}; }
float c_mix(F3 a, M b) { return (a.x - a.y) * a.z + b.f + b.i * 100; }

int main(void) {
  D2 sum = add((D2){1, 2}, (D2){10, 20.5});
  if (sum.x != 11 || sum.y != 22.5) return 1;
  if (mix((F3){5, 1, 0.5f}, (M){{0.25f, -7}}) != -4.75f) return 2;
  F2 swapped = swap((F2){1.5f, -2});
  if (swapped.x != -2 || swapped.y != 1.5f) return 3;
  if (call_mix(4, 3) != 310.75f) return 4;
  return call_add(5) != (7 - 10) * 10.0 ? 5 : 0;
}
