# iii-sdk-macros

The procedural macros of [`iii-sdk`](https://crates.io/crates/iii-sdk). Use them through `iii-sdk`:

```rust
#[iii_sdk::function(description = "Create an order")]
pub async fn create(order: NewOrder) -> Result<Order, iii_sdk::Error> {
    // ...
}
```

Do not depend on this crate directly: its expansion names `iii_sdk`.
