//! Provider contract only. Networking, cache and analysis run outside the audio thread.
#![forbid(unsafe_code)]

use std::{error::Error, future::Future, path::PathBuf, pin::Pin};

pub type Response<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, Box<dyn Error + Send + Sync>>> + Send + 'a>>;

pub struct SampleHit {
    pub provider: String,
    pub remote_id: String,
    pub title: String,
    pub author: String,
    pub source_url: String,
    pub license_url: String,
}

pub enum Quality {
    Preview,
    Original,
}

/// Object-safe so a search can fan out over multiple registered providers.
pub trait SampleProvider: Send + Sync {
    fn search<'a>(&'a self, query: &'a str, page: u32) -> Response<'a, Vec<SampleHit>>;

    /// Stream to a temporary file provided by the cache. Credentials stay in the provider.
    fn fetch<'a>(
        &'a self,
        hit: &'a SampleHit,
        quality: Quality,
        destination: PathBuf,
    ) -> Response<'a, ()>;
}
