//! Local model adapters and control-plane contracts.
#![forbid(unsafe_code)]
pub mod flash;

use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

pub enum Task {
    Flash(flash::Request),
    DraftScore {
        lyrics: String,
        tags: Vec<String>,
    },
    RenderSong {
        lyrics: String,
        tags: Vec<String>,
        abc: String,
        reference: Option<PathBuf>,
    },
    Arrange {
        prompt: String,
        reference: Option<PathBuf>,
    },
    Sound {
        prompt: String,
        seconds: f32,
    },
    Separate {
        audio: PathBuf,
    },
    Transcribe {
        audio: PathBuf,
    },
    ComfyWorkflow {
        api_json: String,
    },
}

pub enum Artifact {
    Score(String),
    Wav(PathBuf),
    Stems(Vec<(String, PathBuf)>),
    Midi(PathBuf),
}

pub enum JobEvent {
    Queued,
    Progress { completed: u32, total: Option<u32> },
    Finished(Vec<Artifact>),
    Failed(String),
    Cancelled,
}

/// The UI owns the job-to-project mapping and ignores results for closed projects.
/// The implementation will queue work on Tokio and deliver events to the control thread.
pub trait AiAudioOrchestrator: Send + Sync {
    fn submit(&self, task: Task) -> Result<JobId, String>;
    fn cancel(&self, id: JobId);
    fn try_event(&self) -> Option<(JobId, JobEvent)>;
}
