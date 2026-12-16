// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: the Enforced grade of functions whose worker runs sealed.

use uuid::Uuid;

use crate::engine::Engine;

impl Engine {
    /// Called after every change of live seal or breach state of the connections `owners`
    /// in `namespace`: arm, ready, revoke, lease loss, resume, control loss, bind while live,
    /// unbind, breach and clear. Called outside the seal registry lock.
    pub(crate) fn sync_fx_seal(&self, namespace: &str, owners: &[Uuid]) {
        let _ = (namespace, owners);
    }
}
