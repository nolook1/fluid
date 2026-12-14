// SPDX-License-Identifier: MPL-2.0
// Shared by the wasm fixture and the native side of tests/wasm.rs.
// Integer-only Rust that exercises what the translator must get right:
// loops, matches (br_table), trait objects (call_indirect), recursion,
// slices and memcpy, 64- and 128-bit arithmetic, and core::fmt.

use core::fmt::Write;

pub trait Shape {
    fn area(&self) -> i64;
    fn name(&self) -> &'static str;
}

struct Rect(i64, i64);
struct Tri(i64, i64);
struct Square(i64);

impl Shape for Rect {
    fn area(&self) -> i64 {
        self.0.wrapping_mul(self.1)
    }
    fn name(&self) -> &'static str {
        "rect"
    }
}
impl Shape for Tri {
    fn area(&self) -> i64 {
        self.0.wrapping_mul(self.1) / 2
    }
    fn name(&self) -> &'static str {
        "tri"
    }
}
impl Shape for Square {
    fn area(&self) -> i64 {
        self.0.wrapping_mul(self.0)
    }
    fn name(&self) -> &'static str {
        "square"
    }
}

#[derive(Clone, Copy)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Shl,
    Shr,
    Rot,
    Xor,
}

fn apply(op: Op, a: i64, b: i64) -> i64 {
    match op {
        Op::Add => a.wrapping_add(b),
        Op::Sub => a.wrapping_sub(b),
        Op::Mul => a.wrapping_mul(b),
        Op::Div => a.checked_div(b).unwrap_or(-1),
        Op::Rem => a.checked_rem(b).unwrap_or(-2),
        Op::Shl => a.wrapping_shl(b as u32),
        Op::Shr => a.wrapping_shr(b as u32),
        Op::Rot => (a as u64).rotate_left(b as u32) as i64,
        Op::Xor => a ^ b,
    }
}

fn fib(n: u32) -> u64 {
    if n < 2 { n as u64 } else { fib(n - 1) + fib(n - 2) }
}

struct Buf {
    b: [u8; 256],
    n: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.b.len() - self.n;
        let k = s.len().min(room);
        self.b[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
        self.n += k;
        Ok(())
    }
}

pub fn run(n: u32, out: &mut dyn FnMut(u8)) -> u64 {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ n as u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut v = [0u32; 64];
    for e in v.iter_mut() {
        *e = next() as u32;
    }
    v.sort_unstable();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for e in v {
        h = (h ^ e as u64).wrapping_mul(0x100_0000_01b3);
    }
    let ops = [Op::Add, Op::Sub, Op::Mul, Op::Div, Op::Rem, Op::Shl, Op::Shr, Op::Rot, Op::Xor];
    let mut acc = n as i64;
    for i in 0..200 {
        let op = ops[(next() % ops.len() as u64) as usize];
        acc = apply(op, acc, (next() as i64) >> (i % 64));
    }
    let shapes: [&dyn Shape; 3] = [&Rect(n as i64, 7), &Tri(n as i64, 9), &Square(n as i64 + 1)];
    let mut area = 0i64;
    let mut names = 0usize;
    for s in shapes {
        area = area.wrapping_add(s.area());
        names += s.name().len();
    }
    let wide = (h as u128 * acc as u64 as u128) ^ ((area as u128) << 70);
    let bits = (h.leading_zeros() + h.trailing_zeros() + h.count_ones()) as u64;
    let mut buf = Buf { b: [0; 256], n: 0 };
    let _ = writeln!(buf, "n={n} fib={} acc={acc:#x} area={area} names={names} wide={wide:x} bits={bits}", fib(n % 20));
    for &c in &buf.b[..buf.n] {
        out(c);
    }
    h ^ acc as u64 ^ (wide as u64) ^ ((wide >> 64) as u64) ^ bits ^ fib(n % 20)
}

/// Panics (an out-of-bounds index) when `i` >= 4.
pub fn boom(i: u32) -> u32 {
    let a = [1u32, 2, 3, 4];
    let i = core::hint::black_box(i as usize);
    a[i]
}
