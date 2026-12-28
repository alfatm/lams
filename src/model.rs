//! The model that turns a text into a vector of its meaning. It runs here, on the CPU: no text leaves the host.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;
use tract_onnx::prelude::*;

use crate::{Error, Result};

/// Stored beside every vector: vectors of different models cannot be compared.
pub const ID: &str = "bge-small-en-v1.5";
pub const DIMENSIONS: usize = 384;
/// The model reads no further. The words of a longer text are still found by the other lanes.
const TOKENS_MAX: usize = 512;
/// The model was trained with these words before a query, and none before a passage.
const QUERY_PREFIX: &str = "Represent this sentence for searching relevant passages: ";

const SOURCE: &str = "https://huggingface.co/Xenova/bge-small-en-v1.5/resolve/ea104dacec62c0de699686887e3f920caeb4f3e3";
const NETWORK: &str = "model.onnx";
const VOCABULARY: &str = "tokenizer.json";
/// Name here, path at the source, SHA-256.
const FILES: [(&str, &str, &str); 2] = [
    (NETWORK, "onnx/model.onnx", "828e1496d7fabb79cfa4dcd84fa38625c0d3d21da474a00f08db0f559940cf35"),
    (VOCABULARY, "tokenizer.json", "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66"),
];

type Network = Arc<TypedRunnableModel>;

/// Turns a text into its meaning.
pub trait Embed: Send + Sync {
    fn embed(&self, text: &str) -> std::result::Result<Vec<f32>, String>;
}

#[derive(Clone)]
pub struct Model(Arc<dyn Embed>);

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Model").field(&ID).finish()
    }
}

impl Model {
    pub fn new(embed: impl Embed + 'static) -> Self {
        Self(Arc::new(embed))
    }

    /// The reason of a failure is told by every search until it is mended.
    pub fn load(dir: &Path) -> std::result::Result<Self, String> {
        if !dir.join(NETWORK).exists() {
            return Err("the model is not installed, run `lams model install`".into());
        }
        let broken = |error: String| format!("the model in {} does not load: {error}", dir.display());
        let tokenizer = tokenizers::from_file(dir.join(VOCABULARY)).map_err(|error| broken(error.to_string()))?;
        let (network, inputs) = network(&dir.join(NETWORK)).map_err(|error| broken(error.to_string()))?;
        Ok(Self::new(Bge { network, tokenizer, inputs }))
    }

    pub async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        self.embed(format!("{QUERY_PREFIX}{text}")).await
    }

    pub async fn embed_memory(&self, title: &str, content: &str) -> Result<Vec<f32>> {
        self.embed(format!("{title}\n{content}")).await
    }

    async fn embed(&self, text: String) -> Result<Vec<f32>> {
        let model = self.clone();
        let done = tokio::task::spawn_blocking(move || model.0.embed(&text)).await;
        done.map_err(|error| Error::ModelUnavailable(error.to_string()))?.map_err(Error::ModelUnavailable)
    }
}

struct Bge {
    network: Network,
    tokenizer: Tokenizer,
    /// The order in which the network takes ids, mask and types.
    inputs: Vec<String>,
}

impl Embed for Bge {
    fn embed(&self, text: &str) -> std::result::Result<Vec<f32>, String> {
        let encoded = self.tokenizer.encode(text, &Default::default()).wait().map_err(|error| error.to_string())?;
        let encoded = encoded.first().ok_or("no tokens")?;
        let ids: Vec<i64> = encoded.ids().iter().take(TOKENS_MAX).map(|id| i64::from(*id)).collect();
        self.meaning(&ids).map_err(|error| error.to_string())
    }
}

impl Bge {
    fn meaning(&self, ids: &[i64]) -> TractResult<Vec<f32>> {
        let row = |values: Vec<i64>| -> TractResult<TValue> {
            Ok(tract_ndarray::Array2::from_shape_vec((1, ids.len()), values)?.into_tensor().into())
        };
        let inputs = self.inputs.iter().map(|name| match name.as_str() {
            "input_ids" => row(ids.to_vec()),
            "attention_mask" => row(vec![1; ids.len()]),
            _ => row(vec![0; ids.len()]),
        });
        let output = self.network.run(inputs.collect::<TractResult<TVec<TValue>>>()?)?;
        // The first token stands for the whole text.
        let states = output[0].to_plain_array_view::<f32>()?;
        let first: Vec<f32> = states.iter().take(DIMENSIONS).copied().collect();
        let length = first.iter().map(|x| x * x).sum::<f32>().sqrt();
        Ok(first.into_iter().map(|x| x / length).collect())
    }
}

fn network(path: &Path) -> TractResult<(Network, Vec<String>)> {
    let mut network = tract_onnx::onnx().model_for_path(path)?;
    let length = network.symbols.sym("length");
    let inputs: Vec<String> =
        network.input_outlets()?.iter().map(|input| network.node(input.node).name.clone()).collect();
    for input in 0..inputs.len() {
        network
            .set_input_fact(input, InferenceFact::dt_shape(i64::datum_type(), tvec!(1.to_dim(), length.to_dim())))?;
    }
    Ok((network.into_optimized()?.into_runnable()?, inputs))
}

/// Puts the pinned files into `dir`: from another directory, or from the network when none is given.
pub fn install(dir: &Path, from: Option<&Path>) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|error| unwritable(dir, &error))?;
    for (name, path, checksum) in FILES {
        let bytes = match from {
            Some(from) => {
                let file = from.join(name);
                std::fs::read(&file).map_err(|error| Error::ModelUnavailable(format!("{}: {error}", file.display())))?
            }
            None => download(&format!("{SOURCE}/{path}"))?,
        };
        let found: String = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        if found != checksum {
            return Err(Error::ModelUnavailable(format!("{name} is not the pinned file: its SHA-256 is {found}")));
        }
        // An interrupted installation must not look like a finished one.
        let partial = dir.join(format!("{name}.partial"));
        let written = std::fs::write(&partial, &bytes).and_then(|()| std::fs::rename(&partial, dir.join(name)));
        written.map_err(|error| unwritable(dir, &error))?;
    }
    Ok(())
}

fn unwritable(dir: &Path, error: &std::io::Error) -> Error {
    Error::ModelUnavailable(format!("cannot write to {}: {error}", dir.display()))
}

fn download(url: &str) -> Result<Vec<u8>> {
    const MODEL_MAX_BYTES: u64 = 512 * 1024 * 1024;
    let answer = ureq::get(url)
        .call()
        .and_then(|mut answer| answer.body_mut().with_config().limit(MODEL_MAX_BYTES).read_to_vec());
    answer.map_err(|error| Error::ModelUnavailable(format!("{url}: {error}")))
}

/// `LAMS_MODEL_DIR`, or the user's data directory.
pub fn directory() -> Result<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = || set("XDG_DATA_HOME").or_else(|| Some(set("HOME")?.join(".local/share")));
    set("LAMS_MODEL_DIR")
        .or_else(|| Some(data()?.join("lams/models").join(ID)))
        .ok_or_else(|| Error::ModelUnavailable("set LAMS_MODEL_DIR, there is no HOME".into()))
}
