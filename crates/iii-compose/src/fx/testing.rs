// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the unit tests of more than one module of `fx` need.

use std::fs;
use std::path::PathBuf;

use super::json::{Json, Obj};

pub fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("JSON")
}

pub fn obj(text: &str) -> Obj {
    json(text).as_obj().cloned().expect("an object")
}

/// A project in a temp folder.
pub struct Tree(tempfile::TempDir);

impl Tree {
    pub fn new() -> Self {
        Tree(tempfile::tempdir().expect("a temp folder"))
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        fs::canonicalize(self.0.path())
            .expect("canonical")
            .join(relative)
    }

    pub fn write(&self, relative: &str, text: &str) -> &Self {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
        self
    }
}
