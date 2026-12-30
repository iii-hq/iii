// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The check of a call against the limits of its caller, with the function that a queue job names.
//!
//! The queue calls that function later, in a new chain without these limits. So who queues it must
//! be allowed to call it: by an `enqueue` action, and by a direct call of the queue provider.

use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use super::{context::FxPath, function_policy::ReferencePlan};
use crate::{
    engine::{
        ENQUEUE_PROVIDER_FUNCTION_ID,
        fx_graph::{FxGraphs, RouteInput, unresolved_reference},
    },
    function::{FunctionsRegistry, HandlerFn},
    observer::ObserverRegistry,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
    workers::worker::rbac_session::Session,
};

pub(crate) struct RouteCheck<'a> {
    pub functions: &'a FunctionsRegistry,
    pub graphs: &'a FxGraphs,
    pub observers: &'a ObserverRegistry,
    /// The connection that calls. `None`: the engine itself.
    pub caller: Option<Uuid>,
    /// Its session, when it has one and gets the errors.
    pub session: Option<&'a Session>,
}

impl RouteCheck<'_> {
    /// [`FxGraphs::check_route`]. With limits on its path, a call of the queue provider also needs
    /// a job whose function passes [`Self::job`]. The function is refused before the provider.
    pub(crate) fn call(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        path: Option<&FxPath>,
        mut input: RouteInput<'_>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        let named = match path.filter(|_| function_id == ENQUEUE_PROVIDER_FUNCTION_ID) {
            Some(path) => self.named_job(path, &mut input)?,
            None => true,
        };
        let entered = self
            .graphs
            .check_route(namespace, function_id, handler, path, input)?;
        if named {
            Ok(entered)
        } else {
            Err(unresolved_reference(function_id, namespace))
        }
    }

    /// The private check of a call of `handler`, which was just looked up. The registration that
    /// makes a private function public puts its handler in place before it opens the function, so
    /// the check can be for another handler than this one: the call runs on the one it was for.
    pub(crate) fn enter(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &mut Arc<HandlerFn>,
    ) -> Result<(), ErrorBody> {
        loop {
            self.observers.route(namespace, function_id, self.caller)?;
            if !self.observers.any_hosted_privately() {
                return Ok(());
            }
            match self.functions.get_handler(namespace, function_id) {
                Some(current) if Arc::ptr_eq(&current, handler) => return Ok(()),
                Some(current) => *handler = current,
                None => return Err(self.functions.not_found(namespace, function_id)),
            }
        }
    }

    /// [`Self::call`] with a handler that passed [`Self::enter`]. A worker that replaces its host,
    /// or a registration again, can have put another in its place since: that one is checked then,
    /// also for a function that is private by now, and the call runs on it.
    pub(crate) fn call_current(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &mut Arc<HandlerFn>,
        path: Option<&FxPath>,
        mut input: RouteInput<'_>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        loop {
            let checked = self.call(namespace, function_id, handler, path, input.again());
            match self.functions.get_handler(namespace, function_id) {
                Some(current) if checked.is_err() && !Arc::ptr_eq(&current, handler) => {
                    *handler = current;
                    self.enter(namespace, function_id, handler)?;
                }
                _ => return checked,
            }
        }
    }

    /// Checks the function of a job under the limits of who queues it, as a call of it.
    pub(crate) fn job(
        &self,
        namespace: &str,
        function_id: &str,
        path: Option<&FxPath>,
        data: RouteInput<'_>,
    ) -> Result<(), ErrorBody> {
        let mut handler = self
            .functions
            .get_handler(namespace, function_id)
            .ok_or_else(|| self.functions.not_found(namespace, function_id))?;
        self.enter(namespace, function_id, &mut handler)?;
        // A job can also call the provider, with one more job in its data.
        self.call_current(namespace, function_id, &mut handler, path, data)
            .map(|_| ())
    }

    /// `false`: the input names no function.
    fn named_job(&self, path: &FxPath, input: &mut RouteInput<'_>) -> Result<bool, ErrorBody> {
        match input {
            // No call yet, so no job.
            RouteInput::Static => Ok(true),
            RouteInput::Payload(job) => {
                let Some((namespace, function_id)) = target(job) else {
                    return Ok(false);
                };
                let data = job.get("data").unwrap_or(&Value::Null);
                self.job(
                    namespace,
                    function_id,
                    Some(path),
                    RouteInput::Payload(data),
                )
                .map_err(|error| self.told(namespace, function_id, data, error))?;
                Ok(true)
            }
            RouteInput::Projected(project) => {
                let job = project(&names());
                let Some((namespace, function_id)) = target(&job) else {
                    return Ok(false);
                };
                self.job(
                    namespace,
                    function_id,
                    Some(path),
                    RouteInput::Projected(&mut |plan| data(project, plan)),
                )
                .map_err(|error| self.told(namespace, function_id, &Value::Null, error))?;
                Ok(true)
            }
        }
    }

    /// The answer for a function that the session does not open is the one of an `enqueue` action:
    /// it says nothing about the function. (A seal refused the job before.)
    fn told(
        &self,
        namespace: &str,
        function_id: &str,
        data: &Value,
        error: ErrorBody,
    ) -> ErrorBody {
        let Some(session) = self.session.filter(|session| session.fx_seal.is_none()) else {
            return error;
        };
        session
            .engine
            .check_invoke_permission(session, Some(namespace), function_id, data, true)
            .map_or_else(|refused| refused.error, |()| error)
    }
}

fn names() -> ReferencePlan {
    ReferencePlan::object([
        ("function_id", true, ReferencePlan::Reference),
        ("namespace", false, ReferencePlan::Reference),
    ])
}

fn data(project: &mut dyn FnMut(&ReferencePlan) -> Value, plan: &ReferencePlan) -> Value {
    let mut job = project(&ReferencePlan::object([("data", false, plan.clone())]));
    job.get_mut("data").map(Value::take).unwrap_or_default()
}

/// A job with only what names its function, and the function of a job in its data.
pub(crate) fn projected_job(project: &mut dyn FnMut(&ReferencePlan) -> Value) -> Value {
    let mut job = project(&names());
    if job.get("function_id").and_then(Value::as_str) == Some(ENQUEUE_PROVIDER_FUNCTION_ID) {
        job["data"] = projected_job(&mut |plan| data(project, plan));
    }
    job
}

/// The namespace and the id of the function that a job names, read as the queue worker reads them:
/// no namespace, and `null`, is `default`. A projected job has `null` also for another type, which
/// the queue worker refuses.
pub(crate) fn target(job: &Value) -> Option<(&str, &str)> {
    let function_id = job.get("function_id")?.as_str()?;
    let namespace = match job.get("namespace") {
        None | Some(Value::Null) => DEFAULT_NAMESPACE,
        Some(namespace) => namespace.as_str().filter(|name| !name.trim().is_empty())?,
    };
    Some((namespace, function_id))
}
