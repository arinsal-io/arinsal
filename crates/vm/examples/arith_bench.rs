use arinsal_arith::{band, bsl, mul};
use arinsal_term::{ProcessHeap, Term, VecHeap};
use std::hint::black_box;
use std::time::Instant;

fn power_of_two(bit: usize) -> Vec<u64> {
    let mut digits = vec![0; bit / 64 + 1];
    digits[bit / 64] = 1_u64 << (bit % 64);
    digits
}

fn power_of_three(exponent: usize) -> Vec<u64> {
    let mut digits = vec![1_u64];
    for _ in 0..exponent {
        let mut carry = 0_u128;
        for digit in &mut digits {
            let product = u128::from(*digit) * 3 + carry;
            *digit = product as u64;
            carry = product >> 64;
        }
        if carry != 0 {
            digits.push(carry as u64);
        }
    }
    digits
}

fn add_small(digits: &mut Vec<u64>, value: u64) {
    let mut carry = value;
    for digit in digits.iter_mut() {
        let (sum, overflow) = digit.overflowing_add(carry);
        *digit = sum;
        if !overflow {
            return;
        }
        carry = 1;
    }
    if carry != 0 {
        digits.push(carry);
    }
}

fn all_low_bits(bits: usize) -> Vec<u64> {
    let mut digits = vec![u64::MAX; bits / 64];
    if !bits.is_multiple_of(64) {
        digits.push((1_u64 << (bits % 64)) - 1);
    }
    digits
}

fn term(digits: &[u64], heap: &mut VecHeap) -> Term {
    arinsal_arith::big::from_digits(digits, false, heap).unwrap()
}

fn main() {
    // The benchmarked code runs on the one runtime: erl_start's init and scheduler threads.
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut inputs = VecHeap::new();
    let a = term(&power_of_two(1000), &mut inputs);
    let b = term(&power_of_three(700), &mut inputs);
    let mut a_alt_digits = power_of_two(1000);
    add_small(&mut a_alt_digits, 1);
    let a_alt = term(&a_alt_digits, &mut inputs);
    let x = term(&all_low_bits(4096), &mut inputs);
    let mut y_digits = power_of_two(4095);
    add_small(&mut y_digits, 12_345);
    let y = term(&y_digits, &mut inputs);
    let mut x_alt_digits = all_low_bits(4096);
    for _ in 0..2 {
        let mut borrow = true;
        for digit in &mut x_alt_digits {
            let (value, next) = digit.overflowing_sub(u64::from(borrow));
            *digit = value;
            borrow = next;
            if !borrow {
                break;
            }
        }
    }
    let x_alt = term(&x_alt_digits, &mut inputs);
    let shift = Term::small(31).unwrap();
    let mut output = ProcessHeap::new();
    let now = Instant::now();
    for i in 0..20_000 {
        black_box(mul([a, a_alt][i % 2], b, &mut output).unwrap());
    }
    println!(
        "mul_2pow1000_3pow700_20000_us={}",
        now.elapsed().as_micros()
    );
    let now = Instant::now();
    for i in 0..20_000 {
        black_box(bsl([x, x_alt][i % 2], shift, &mut output).unwrap());
    }
    println!("bsl_4096_20000_us={}", now.elapsed().as_micros());
    let now = Instant::now();
    for i in 0..20_000 {
        black_box(band([x, x_alt][i % 2], y, &mut output).unwrap());
    }
    println!("band_4096_20000_us={}", now.elapsed().as_micros());
    let now = Instant::now();
    for _ in 0..200 {
        let mut heap = ProcessHeap::new();
        let mut n = Term::small(1).unwrap();
        for k in 2..=1000 {
            n = mul(n, Term::small(k).unwrap(), &mut heap).unwrap();
        }
        black_box(n);
    }
    println!("factorial_1000_200_us={}", now.elapsed().as_micros());
}
