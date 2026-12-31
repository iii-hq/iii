use futures::StreamExt;

fn write(name: &str) {
    println!("{name}");
}

async fn plain(urgent: bool) {
    if urgent {
        write("plain");
    }
}

#[async_trait::async_trait]
trait Keep: Sync {
    async fn keep(&self, urgent: bool);
    async fn line(&self, urgent: bool) { if urgent { write("line") } }
}

#[async_trait::async_trait]
impl Keep for () {
    async fn keep(&self, urgent: bool) {
        println!("keep");
        if urgent {
            write("keep");
        }
    }
}

#[tracing::instrument]
async fn traced(urgent: bool) {
    if urgent {
        write("traced");
    }
}

fn items(urgent: bool) -> impl futures::Stream<Item = u32> {
    async_stream::stream! {
        yield 1;
        if urgent {
            write("items");
        }
    }
}

#[cfg(windows)]
fn windows() {
    write("windows");
}

#[tokio::main]
async fn main() {
    let urgent = std::env::args().count() > 9;
    plain(urgent).await;
    let keep: &dyn Keep = &();
    keep.keep(urgent).await;
    keep.line(urgent).await;
    traced(urgent).await;
    println!("{}", std::pin::pin!(items(urgent)).count().await);
    #[cfg(windows)]
    windows();
}
