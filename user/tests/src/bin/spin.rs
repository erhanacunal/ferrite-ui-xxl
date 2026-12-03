//! Three seconds of a loop that never calls the kernel but to read the time: the timer must
//! take the core from it, so the board goes on (its apps, the network).

#![no_std]
#![no_main]

use ferrite_sys::println;

ferrite_sys::entry!(main);

fn main() -> i32 {
    let start = ferrite_sys::time_us();
    let mut n: u64 = 0;
    for second in 1..=3 {
        let until = start + second * 1_000_000;
        // (time read only now and then: most of the loop is the loop)
        loop {
            for _ in 0..10_000 {
                n = core::hint::black_box(n + 1);
            }
            if ferrite_sys::time_us() >= until {
                break;
            }
        }
        println!("spin: {second} s, {n} turns");
    }
    0
}
