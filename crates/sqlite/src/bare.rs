//! The math functions SQLite calls on bare metal (no C library): Rust's
//! libm, as `ferrite_sqlite_<name>` (build.rs renames SQLite's calls).

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_acos(x: f64) -> f64 {
    libm::acos(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_acosh(x: f64) -> f64 {
    libm::acosh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_asin(x: f64) -> f64 {
    libm::asin(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_asinh(x: f64) -> f64 {
    libm::asinh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_atan(x: f64) -> f64 {
    libm::atan(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_atanh(x: f64) -> f64 {
    libm::atanh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_ceil(x: f64) -> f64 {
    libm::ceil(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_cos(x: f64) -> f64 {
    libm::cos(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_cosh(x: f64) -> f64 {
    libm::cosh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_exp(x: f64) -> f64 {
    libm::exp(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_floor(x: f64) -> f64 {
    libm::floor(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_log(x: f64) -> f64 {
    libm::log(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_log10(x: f64) -> f64 {
    libm::log10(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_log2(x: f64) -> f64 {
    libm::log2(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_sin(x: f64) -> f64 {
    libm::sin(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_sinh(x: f64) -> f64 {
    libm::sinh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_sqrt(x: f64) -> f64 {
    libm::sqrt(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_tan(x: f64) -> f64 {
    libm::tan(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_tanh(x: f64) -> f64 {
    libm::tanh(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_trunc(x: f64) -> f64 {
    libm::trunc(x)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_atan2(x: f64, y: f64) -> f64 {
    libm::atan2(x, y)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_fmod(x: f64, y: f64) -> f64 {
    libm::fmod(x, y)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_pow(x: f64, y: f64) -> f64 {
    libm::pow(x, y)
}
