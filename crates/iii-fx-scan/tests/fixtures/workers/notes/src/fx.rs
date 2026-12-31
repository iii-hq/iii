//! The effect types. In this demo each worker has a copy; the iii SDK would export them.
//!
//! `value.fx::<E>()` returns the value as it is. The type E says what the
//! operation does. The compiler checks E.

#![allow(dead_code)]

use std::marker::PhantomData;

/// Where the address of a host comes from.
pub enum Address {
    /// A host and a port that do not change.
    Fixed { host: &'static str, port: u16 },
    /// The env of the worker that has the address. The type has the key, not the value.
    Env { key: &'static str },
    /// The key of the configuration of the worker that has the address, as `feed.url`.
    Config { key: &'static str },
}

/// Where a resource is.
pub enum Place {
    /// A table of a store. The store is the address of the database, as `Pg::ADDRESS`.
    Table {
        store: Address,
        name: &'static str,
    },
    Folder {
        path: &'static str,
    },
    File {
        path: &'static str,
    },
    /// Data that the worker keeps in its own memory.
    Memory {
        name: &'static str,
    },
}

/// What a function reads, writes or deletes.
pub trait Resource {
    const PLACE: Place;
}

/// A host that the worker connects to.
pub trait Host {
    const ADDRESS: Address;
}

/// A function of a worker. Codegen can make these from the catalog.
pub trait Function {
    const ID: &'static str;
}

pub struct Read<R: Resource>(PhantomData<R>);
pub struct Write<R: Resource>(PhantomData<R>);
pub struct Delete<R: Resource>(PhantomData<R>);
pub struct Get<H: Host>(PhantomData<H>);
pub struct Post<H: Host>(PhantomData<H>);
/// A connection with no HTTP: a database driver, SMTP, SFTP.
pub struct Connect<H: Host>(PhantomData<H>);
pub struct Call<F: Function>(PhantomData<F>);

/// One of the types above.
pub trait Effect {}
impl<R: Resource> Effect for Read<R> {}
impl<R: Resource> Effect for Write<R> {}
impl<R: Resource> Effect for Delete<R> {}
impl<H: Host> Effect for Get<H> {}
impl<H: Host> Effect for Post<H> {}
impl<H: Host> Effect for Connect<H> {}
impl<F: Function> Effect for Call<F> {}

// A law says what a function leaves when it is called again, or in another
// order. No test proves a law: it is the word of the author. It goes on the
// statement that registers the function.

/// Two calls with one payload leave what one call leaves.
pub struct Idempotent;
/// Two calls leave the same in any order.
pub struct Commutative;
/// One payload gives one result.
pub struct Deterministic;
impl Effect for Idempotent {}
impl Effect for Commutative {}
impl Effect for Deterministic {}

pub trait Fx: Sized {
    /// Returns the value as it is. The type E says what the operation does.
    #[inline(always)]
    fn fx<E: Effect>(self) -> Self {
        self
    }
}
impl<T> Fx for T {}
