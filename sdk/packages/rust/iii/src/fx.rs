//! Effect types: what a function does outside its own process.
//!
//! An author puts a type on each operation that touches the outside world, on
//! the line of that operation, and a law on the statement that registers the
//! function. The types do not run and generate no code: `value.fx::<E>()`
//! returns `value` as it is. The compiler checks the type, and `fx::check`
//! reads the line.
//!
//! ```
//! use iii_sdk::fx::{Address, Fx, Host, Location, Place, Resource, Write};
//!
//! /// The folder of the store. The configuration of the worker has the path.
//! struct Store;
//! impl Resource for Store {
//!     const PLACE: Place = Place::Folder {
//!         path: Location::Config { key: "adapter.config.file_path", default: Some("data/state") },
//!     };
//! }
//!
//! /// A host that the worker connects to.
//! struct Redis;
//! impl Host for Redis {
//!     const ADDRESS: Address = Address::Config {
//!         key: "adapter.config.redis_url",
//!         default: Some("redis://localhost:6379"),
//!     };
//! }
//!
//! fn save(entries: &mut Vec<String>, entry: String) {
//!     entries.push(entry).fx::<Write<Store>>(); // the effect, on the operation
//! }
//! # let mut entries = Vec::new();
//! # save(&mut entries, "a".into());
//! # assert_eq!(entries, ["a"]);
//! ```
//!
//! A law goes on the registration, as `RegisterFunction::new(..).fx::<Idempotent>()`. So do the
//! errors of the function, as `.fx::<Throws<SoldOut>>()` or `.fx::<Throws<(SoldOut, NotFound)>>()`.
//!
//! A type that is not an effect does not compile:
//!
//! ```compile_fail
//! use iii_sdk::fx::{Fx, Write};
//! struct NotAResource;
//! let _ = 1.fx::<Write<NotAResource>>();
//! ```
//!
//! ```compile_fail
//! use iii_sdk::fx::Fx;
//! let _ = 1.fx::<u32>();
//! ```

use std::marker::PhantomData;

/// Where the address of a host comes from. The value is always the whole
/// address: a URL, or a host and a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Address {
    /// A host and a port that do not change.
    Fixed { host: &'static str, port: u16 },
    /// An environment variable of the worker. The type has the key, never the value.
    Env {
        key: &'static str,
        /// The value that the worker uses when the variable does not exist.
        default: Option<&'static str>,
    },
    /// A key of the configuration of the worker, as `adapter.config.redis_url`.
    Config {
        key: &'static str,
        /// The value that the worker uses when the key does not exist.
        default: Option<&'static str>,
    },
}

/// Where the path of a folder or a file comes from. The value is always the
/// whole path. The name is `Location`, not `Path`, to keep clear of
/// `std::path::Path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Location {
    /// A path that does not change.
    Fixed { path: &'static str },
    /// An environment variable of the worker. The type has the key, never the value.
    Env {
        key: &'static str,
        /// The value that the worker uses when the variable does not exist.
        default: Option<&'static str>,
    },
    /// A key of the configuration of the worker, as `adapter.config.file_path`.
    Config {
        key: &'static str,
        /// The value that the worker uses when the key does not exist.
        default: Option<&'static str>,
    },
}

/// Where a resource is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Place {
    /// A table of a store. The store is the address of the database.
    Table { store: Address, name: &'static str },
    /// A folder. The function reads or writes the files in it.
    Folder { path: Location },
    /// One file.
    File { path: Location },
    /// Data that the worker keeps in its own memory.
    Memory { name: &'static str },
}

/// What a function reads, writes or deletes.
pub trait Resource {
    const PLACE: Place;
}

/// A host that the worker connects to.
pub trait Host {
    const ADDRESS: Address;
}

/// A function of a worker, for a call that the check cannot read.
pub trait Function {
    const ID: &'static str;
}

/// Reads the resource `R`.
pub struct Read<R: Resource>(PhantomData<R>);
/// Writes the resource `R`.
pub struct Write<R: Resource>(PhantomData<R>);
/// Deletes the resource `R`.
pub struct Delete<R: Resource>(PhantomData<R>);
/// An HTTP GET to the host `H`.
pub struct Get<H: Host>(PhantomData<H>);
/// An HTTP POST to the host `H`.
pub struct Post<H: Host>(PhantomData<H>);
/// A connection with no HTTP to the host `H`: a database driver, SMTP, SFTP.
pub struct Connect<H: Host>(PhantomData<H>);
/// A call to the function `F`, only when the check cannot read its id.
pub struct Call<F: Function>(PhantomData<F>);

// A law says what a function leaves when it is called again, or in another
// order. `fx::check` tests it with the cases of the function: it repeats the calls and compares.

/// Two calls with one payload leave what one call leaves.
pub struct Idempotent;
/// Two calls leave the same in any order.
pub struct Commutative;
/// One payload gives one result.
pub struct Deterministic;

/// An error of a function, by the code that its callers get.
pub trait ErrorCode {
    const CODE: &'static str;
}

/// The function ends with the error `E`, or with one of `(A, B)`. The errors are in the interface
/// that its callers read, and a case of `fx::check` that ends with another one is an error.
pub struct Throws<E: ErrorCodes>(PhantomData<E>);

/// One [`ErrorCode`], or up to eight of them as a tuple.
pub trait ErrorCodes {}

impl<E: ErrorCode> ErrorCodes for E {}

macro_rules! error_codes {
    ($($name:ident)*) => {
        impl<$($name: ErrorCode),*> ErrorCodes for ($($name,)*) {}
    };
}

error_codes!(A B);
error_codes!(A B C);
error_codes!(A B C D);
error_codes!(A B C D E);
error_codes!(A B C D E F);
error_codes!(A B C D E F G);
error_codes!(A B C D E F G H);

mod sealed {
    pub trait Sealed {}
}

/// An effect, a law or the errors of a function: one of the types of this module, and no other.
pub trait Effect: sealed::Sealed {}

macro_rules! effect {
    ($($name:ident<$param:ident: $bound:ident>),* $(,)?) => {$(
        impl<$param: $bound> sealed::Sealed for $name<$param> {}
        impl<$param: $bound> Effect for $name<$param> {}
    )*};
}

effect!(
    Read<R: Resource>,
    Write<R: Resource>,
    Delete<R: Resource>,
    Get<H: Host>,
    Post<H: Host>,
    Connect<H: Host>,
    Call<F: Function>,
    Throws<E: ErrorCodes>,
);

macro_rules! law {
    ($($name:ident),* $(,)?) => {$(
        impl sealed::Sealed for $name {}
        impl Effect for $name {}
    )*};
}

law!(Idempotent, Commutative, Deterministic);

/// `value.fx::<E>()` says that the operation that gives `value` has the
/// effect `E`, or that the registration has the law or the errors `E`.
pub trait Fx: Sized {
    /// Returns the value as it is.
    #[inline(always)]
    fn fx<E: Effect>(self) -> Self {
        self
    }
}

impl<T> Fx for T {}

#[cfg(test)]
mod tests {
    use super::*;

    struct Notes;
    impl Resource for Notes {
        const PLACE: Place = Place::Memory { name: "notes" };
    }

    struct Pg;
    impl Host for Pg {
        const ADDRESS: Address = Address::Fixed {
            host: "pg.internal",
            port: 5432,
        };
    }

    struct Orders;
    impl Resource for Orders {
        const PLACE: Place = Place::Table {
            store: Pg::ADDRESS,
            name: "orders",
        };
    }

    struct Feed;
    impl Host for Feed {
        const ADDRESS: Address = Address::Env {
            key: "FEED_URL",
            default: None,
        };
    }

    struct Drafts;
    impl Resource for Drafts {
        const PLACE: Place = Place::Folder {
            path: Location::Fixed {
                path: "data/drafts",
            },
        };
    }

    struct Pulled;
    impl Resource for Pulled {
        const PLACE: Place = Place::File {
            path: Location::Env {
                key: "PULLED_FILE",
                default: Some("pulled.json"),
            },
        };
    }

    struct Save;
    impl Function for Save {
        const ID: &'static str = "notes::save";
    }

    #[test]
    fn fx_returns_the_value() {
        assert_eq!(7.fx::<Write<Notes>>(), 7);
        assert_eq!("a".to_string().fx::<Read<Orders>>(), "a");
        assert_eq!(Some(1).fx::<Delete<Drafts>>(), Some(1));
        assert_eq!(().fx::<Get<Feed>>(), ());
        assert_eq!(2.fx::<Post<Pg>>().fx::<Connect<Pg>>(), 2);
        assert_eq!(3.fx::<Call<Save>>(), 3);
        assert_eq!(4.fx::<Read<Pulled>>(), 4);
    }

    struct SoldOut;
    impl ErrorCode for SoldOut {
        const CODE: &'static str = "SOLD_OUT";
    }

    struct NotFound;
    impl ErrorCode for NotFound {
        const CODE: &'static str = "NOT_FOUND";
    }

    #[test]
    fn a_law_goes_on_any_value() {
        let handler = |x: u32| x + 1;
        let handler = handler
            .fx::<Idempotent>()
            .fx::<Commutative>()
            .fx::<Deterministic>()
            .fx::<Throws<SoldOut>>()
            .fx::<Throws<(SoldOut, NotFound)>>();
        assert_eq!(handler(1), 2);
    }

    #[test]
    fn the_places_keep_the_key_and_the_default() {
        assert_eq!(
            Orders::PLACE,
            Place::Table {
                store: Address::Fixed {
                    host: "pg.internal",
                    port: 5432
                },
                name: "orders"
            }
        );
        assert_eq!(
            Feed::ADDRESS,
            Address::Env {
                key: "FEED_URL",
                default: None
            }
        );
        assert_eq!(
            Pulled::PLACE,
            Place::File {
                path: Location::Env {
                    key: "PULLED_FILE",
                    default: Some("pulled.json")
                }
            }
        );
        assert_eq!(Save::ID, "notes::save");
    }
}
