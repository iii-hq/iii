// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! [`thread_safe!`]: states once that the engine's largest types are `Send`
//! and `Sync`, instead of having the compiler work it out at every use.

/// Implements `Send` and `Sync` for a struct, and fails to compile unless
/// every one of its fields is both.
///
/// The compiler derives the two traits itself, but the engine's types refer
/// to each other in circles (a connection holds invocations, which hold the
/// observers that hold the connection), and it keeps no answer it reached
/// through a circle. It walked the whole graph again, some 250 types, from
/// each type in it and in every `async_trait` method: 119 s of the 166 s
/// this crate took to compile. A stated impl is an answer it needs no walk
/// for. Only types on those circles are worth it; the traits say what the
/// derived ones said, and nothing changes at run time.
///
/// List every field. A field that is left out, or is not `Send + Sync`, is a
/// compile error here.
macro_rules! thread_safe {
    ($ty:ident { $($(#[$meta:meta])* $field:ident),* $(,)? }) => {
        const _: () = {
            fn every_field_is_send_and_sync(value: &$ty) {
                fn check<T: Send + Sync>(_: &T) {}
                let $ty { $($(#[$meta])* $field),* } = value;
                $($(#[$meta])* check($field);)*
            }
            let _ = every_field_is_send_and_sync;
        };
        // SAFETY: the function above takes the struct apart without `..`, so
        // it compiles only if each field is `Send + Sync`: the condition under
        // which the compiler would derive both.
        unsafe impl Send for $ty {}
        // SAFETY: as above.
        unsafe impl Sync for $ty {}
    };
}

pub(crate) use thread_safe;
