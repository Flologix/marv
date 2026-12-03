//! `docs/SECURITY.md`, "Images", the exception (#321): the python tool's figures become images only from that tool,
//! only where the session routes them (a model that reads images), never through a link, and re-encoded.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use marv_agent::ToolRunner;
use marv_guards::{TempDir, call, png};
use marv_session::runner::{FigureRoute, SessionToolRunner};
use marv_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRef};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// A tool that says it saved `figure` (the python tool's shape, without an interpreter).
struct Draws {
    name: &'static str,
    figure: PathBuf,
}

#[async_trait]
impl Tool for Draws {
    type Input = Value;
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "draws"
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> marv_core::ToolKind {
        marv_core::ToolKind::Read
    }
    fn provenance(&self) -> marv_core::Provenance {
        marv_core::Provenance::Project
    }
    fn label(&self, _input: &Value) -> String {
        self.name.into()
    }
    async fn run(&self, _input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let mut out = ToolOutput::ok(format!("Figures saved as PNG: {}", self.figure.display()), "1 figure");
        out.figures = vec![self.figure.clone()];
        Ok(out)
    }
}

async fn images_from(dir: &TempDir, name: &'static str, figure: PathBuf, route: Option<FigureRoute>) -> marv_agent::ToolRun {
    let tools: Vec<ToolRef> = vec![Arc::new(Draws { name, figure })];
    let mut runner = SessionToolRunner::new(ToolContext::new(dir.path()), Arc::new(tools));
    runner.figures = route;
    runner.run(call(name, json!({})), CancellationToken::new()).await.unwrap()
}

/// **Only the python tool's figures, only where routed, re-encoded.** With a route (a model that reads images), the
/// python tool's figure becomes one image, without the file's metadata; without one (any other model), none; and
/// another tool that names a figure never gets one, route or not.
///
/// Proven: dropped the `call.name == PYTHON` check in `SessionToolRunner::run` → the "other" case failed; sent
/// figures whatever the route → the unrouted case failed.
#[tokio::test]
async fn figures_become_images_only_from_python_and_only_for_a_model_that_reads_images() {
    let dir = TempDir::new("python-figures");
    let figure = dir.path().join("figure-1.png");
    std::fs::write(&figure, png(4, 3, (4, 3), "GPS 48.8566,2.3522")).unwrap();
    let routed = images_from(&dir, "python", figure.clone(), Some(FigureRoute::default())).await;
    assert_eq!(routed.images.len(), 1, "{}", routed.result.output);
    assert_eq!(routed.images[0].name, "figure-1.png");
    use base64::Engine;
    let sent = base64::engine::general_purpose::STANDARD.decode(routed.images[0].data.as_bytes()).unwrap();
    assert!(!sent.windows(10).any(|w| w == b"GPS 48.856"), "re-encoded, metadata gone");
    let unrouted = images_from(&dir, "python", figure.clone(), None).await;
    assert!(unrouted.images.is_empty());
    assert!(unrouted.result.output.contains("figure-1.png"), "the path is still named");
    let other = images_from(&dir, "other", figure, Some(FigureRoute::default())).await;
    assert!(other.images.is_empty(), "only the python tool's figures become images");
}

/// **Never through a link.** The sandbox can write the figures' folder: a figure that's a link to a picture of the
/// person's is refused, not read and sent.
///
/// Proven: read figures with `images::read_file` (which follows links) → this test failed.
#[tokio::test]
async fn a_figure_is_never_read_through_a_link() {
    let dir = TempDir::new("python-figure-link");
    let private = dir.path().join("private.png");
    std::fs::write(&private, png(2, 2, (2, 2), "x")).unwrap();
    let figure = dir.path().join("figure-1.png");
    std::os::unix::fs::symlink(&private, &figure).unwrap();
    let run = images_from(&dir, "python", figure, Some(FigureRoute::default())).await;
    assert!(run.images.is_empty(), "a link was followed");
    assert!(run.result.output.contains("couldn't be shown"), "{}", run.result.output);
}
