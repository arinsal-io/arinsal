//! Definition of C-ABI exports with a single `#[unsafe(no_mangle)]` site.
//!
//! The emulator link exports these unmangled symbols for the dynamic loader.

macro_rules! export {
    (
        $(
            $(#[$meta:meta])*
            fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? $body:block
        )*
    ) => {
        $(
            $(#[$meta])*
            #[unsafe(no_mangle)]
            pub extern "C" fn $name($($arg: $ty),*) $(-> $ret)? $body
        )*
    };
    ($(#[$meta:meta])* static $name:ident: $ty:ty = $value:expr;) => {
        $(#[$meta])*
        #[unsafe(no_mangle)]
        pub static $name: $ty = $value;
    };
}
