//! Public model types.

/// Defines a Soulseek.NET `[Flags]` enum as a `u32` newtype with `NONE` and the given flags.
macro_rules! flags {
    ($(#[$m:meta])* $name:ident { $($flag:ident = $value:expr,)* }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
        pub struct $name(pub u32);

        impl $name {
            pub const NONE: Self = Self(0);
            $(pub const $flag: Self = Self($value);)*

            /// Whether all flags of `other` are set (`HasFlag`); always true for `NONE`.
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            /// Whether any flag of `other` is set.
            pub const fn intersects(self, other: Self) -> bool {
                self.0 & other.0 != 0
            }
        }

        impl std::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }

        impl std::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: Self) {
                self.0 |= rhs.0;
            }
        }

        impl std::ops::BitAnd for $name {
            type Output = Self;
            fn bitand(self, rhs: Self) -> Self {
                Self(self.0 & rhs.0)
            }
        }
    };
}

mod client;
mod file;
mod peer;
mod search;
mod server;
mod transfer;

pub use client::*;
pub use file::*;
pub use peer::*;
pub use search::*;
pub use server::*;
pub use transfer::*;
