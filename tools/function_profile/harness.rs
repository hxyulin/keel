// The generator prepends the fixture and substitutes the selected Rust path.
#[unsafe(no_mangle)]
#[inline(never)]
pub fn keel_profile_call(input: &Input) -> Output {
    __profile_target(input)
}

fn main() {
    let iterations: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    let input = fixture();
    for _ in 0..2 {
        check(&keel_profile_call(std::hint::black_box(&input)));
    }
    if iterations == 0 {
        return;
    }
    for _ in 0..9 {
        let start = std::time::Instant::now();
        for _ in 0..iterations {
            let _ = std::hint::black_box(keel_profile_call(std::hint::black_box(&input)));
        }
        println!("{}", start.elapsed().as_nanos());
    }
}
