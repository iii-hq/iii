//! Worker `notes`, with `#[iii_sdk::function]`: it keeps notes in its memory.
//! Each operation that touches the world has a type: `value.fx::<E>()`.
mod fx;
mod workers; // typed bindings, generated from the interface of each worker

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use fx::{Address, Delete, Fx, Get, Host, Place, Read, Resource, Write};
use iii_sdk::{Error, InitOptions, function, register_worker_from_env};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use workers::{audit, state};

// What the worker reaches. Each type names one thing, once.

/// The notes, in the memory of this worker.
struct Notes;
impl Resource for Notes {
    const PLACE: Place = Place::Memory { name: "notes" };
}

/// The notes, by (tenant, id).
type Store = Arc<Mutex<HashMap<(String, String), String>>>;
static STORE: LazyLock<Store> = LazyLock::new(Store::default);

#[derive(Deserialize, JsonSchema)]
struct GetInput {
    tenant: String,
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SaveInput {
    tenant: String,
    id: String,
    text: String,
}

/// Its id is `notes::get`: the name of the worker and of the function.
#[function(description = "Read one note")]
async fn get(input: GetInput) -> Result<Note, Error> {
    let text = STORE
        .lock()
        .await
        .get(&(input.tenant.clone(), input.id.clone()))
        .cloned()
        .fx::<Read<Notes>>();
    Ok(Note {
        tenant: input.tenant,
        id: input.id,
        text,
    })
}

// `save` calls `state::get` through its binding: it takes no client.
#[iii_sdk::function(description = "Save one note")]
async fn save(input: SaveInput) -> Result<Saved, Error> {
    if input.text.is_empty() {
        // An empty note keeps the text that `state` has for it.
        let request = state::GetInput {
            key: input.id,
            scope: "notes".into(),
        };
        let kept = state::get(request).await?;
        return Ok(Saved::kept(kept));
    }
    STORE
        .lock()
        .await
        .insert((input.tenant, input.id), input.text)
        .fx::<Write<Notes>>();
    Ok(Saved {
        ok: true,
        kept: None,
    })
}

#[derive(Deserialize, JsonSchema)]
struct DeleteInput {
    tenant: String,
    id: String,
}

// A delete goes to the audit log, through the binding of `audit::record`.
// `function_id` keeps the id of the function that had another name.
#[function(function_id = "notes::delete", description = "Delete one note")]
async fn remove(input: DeleteInput) -> Result<Deleted, Error> {
    let was = STORE
        .lock()
        .await
        .remove(&(input.tenant.clone(), input.id.clone()))
        .fx::<Delete<Notes>>();
    let event = json!({ "event": "note-deleted", "tenant": input.tenant, "id": input.id });
    audit::record(event).await?;
    Ok(Deleted {
        id: input.id,
        deleted: was.is_some(),
    })
}

#[tokio::main]
async fn main() {
    // The client of the worker. It registers each function with `#[function]`,
    // and the bindings in workers.rs ask the SDK for it.
    let _iii = register_worker_from_env(InitOptions::default());
    println!("[notes] ready: notes::get, notes::save, notes::delete, notes::pull");
    tokio::signal::ctrl_c().await.ok();
}

/// A feed of notes, of another service. Its address is in the env `FEED_URL`.
struct Feed;
impl Host for Feed {
    const ADDRESS: Address = Address::Env { key: "FEED_URL" };
}

/// The note that `notes::pull` got, on the disk.
struct Pulled;
impl Resource for Pulled {
    const PLACE: Place = Place::File {
        path: "/work/pulled.txt",
    };
}

#[derive(Deserialize, JsonSchema)]
struct PullInput {
    id: String,
}

// A request, then a check of its status, then a write to the disk. No call to a worker.
#[function(description = "Pull one note from the feed")]
async fn pull(input: PullInput) -> Result<PullOutput, Error> {
    let feed = std::env::var("FEED_URL").unwrap_or_default();
    let res = reqwest::get(format!("{feed}/v1/notes/{}", input.id))
        .await
        .fx::<Get<Feed>>()
        .map_err(|e| Error::Handler(e.to_string()))?;
    if !res.status().is_success() {
        return Ok(PullOutput {
            id: input.id,
            pulled: false,
        });
    }
    let text = res
        .text()
        .await
        .map_err(|e| Error::Handler(e.to_string()))?;
    std::fs::write("/work/pulled.txt", text)
        .fx::<Write<Pulled>>()
        .map_err(|e| Error::Handler(e.to_string()))?;
    Ok(PullOutput {
        id: input.id,
        pulled: true,
    })
}

// What each function returns. These types give the response schemas that the
// worker registers, so a caller knows the result of each function.

/// One note. `text` is null when the note is not there.
#[derive(Serialize, JsonSchema)]
struct Note {
    tenant: String,
    id: String,
    text: Option<String>,
}

/// The result of `notes::save`. `kept` is what `state` has, for an empty note.
#[derive(Serialize, JsonSchema)]
struct Saved {
    ok: bool,
    kept: Option<Value>,
}

impl Saved {
    fn kept(value: Value) -> Self {
        Saved {
            ok: true,
            kept: Some(value),
        }
    }
}

/// The result of `notes::delete`. `deleted` is false when the note was not there.
#[derive(Serialize, JsonSchema)]
struct Deleted {
    id: String,
    deleted: bool,
}

/// The result of `notes::pull`.
#[derive(Serialize, JsonSchema)]
struct PullOutput {
    id: String,
    pulled: bool,
}
