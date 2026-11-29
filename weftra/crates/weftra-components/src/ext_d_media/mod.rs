//! Slice (d-media) components: media / AI-API part of slice (d) (spec 10, 6.1). Owner: S2.
//!
//! | Key | Display name | Backing |
//! |---|---|---|
//! | `AssemblyAITranscriptionJobCreator` | AssemblyAI Start Transcript | REST `/v2/upload`, `/v2/transcript` (`assemblyai.rs`) |
//! | `AssemblyAITranscriptionJobPoller` | AssemblyAI Poll Transcript | REST `GET /v2/transcript/{id}` polled |
//! | `AssemblyAIGetSubtitles` | AssemblyAI Get Subtitles | REST `/v2/transcript/{id}/{srt,vtt}` |
//! | `AssemblyAILeMUR` | AssemblyAI LeMUR | REST `/lemur/v3/generate/*` (request bodies NOT verified, see below) |
//! | `AssemblyAIListTranscripts` | AssemblyAI List Transcripts | REST `GET /v2/transcript` |
//! | `AssemblyAITranscriber` | AssemblyAI Transcriber | starter-only (Meeting Summary): upload-free transcript + poll |
//! | `JigsawStackAIScraper`, `JigsawStackAISearch`, `JigsawStackFileRead`, `JigsawStackFileUpload`, `JigsawStackImageGeneration`, `JigsawStackNSFW`, `JigsawStackObjectDetection`, `JigsawStackSentiment`, `JigsawStackTextToSQL`, `JigsawStackTextTranslate`, `JigsawStackVOCR` | JigsawStack | REST (`jigsaw.rs`) |
//! | `VLMRunTranscription` | VLM Run Transcription | REST (`misc.rs`) |
//! | `EmpirioLabsImageGeneration` | EmpirioLabs AI Image Generation | REST `/v1/images/generations` |
//! | `ConvertAstraToTwelveLabs` | Convert Astra DB to Pegasus Input | pure mapping |
//!
//! [verify] outcomes: confirmed against vendor docs (URLs in each file header): AssemblyAI (upload, transcript, list,
//! subtitles), JigsawStack (all eleven; object detection is `/v1/object_detection`, not `/v1/ai/object_detection`), VLM Run
//! (OpenAPI), TwelveLabs embeddings (in `ext_b`). NOT implemented: `TwelveLabsPegasus` and `TwelveLabsPegasusIndexVideo`
//! (the v1.3 docs replaced the index / task / video-id workflow by `POST /v1.3/analyze` on assets and index creation only
//! accepts `marengo3.0`; the `/tasks` reference page was not reachable, so the Langflow indexing flow cannot be confirmed).
//! AssemblyAI LeMUR uses the AssemblyAI SDK's endpoints as Langflow does; the LeMUR reference pages were not in the vendor docs.
//! Secrets are only sent in headers and are redacted from error text.

mod assemblyai;
#[allow(clippy::duplicate_mod)]
#[path = "../ext_c/http.rs"]
mod http;
mod jigsaw;
mod misc;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_templates;

use weftra_core::ComponentRegistry;

use crate::options::BuiltinOptions;

/// Register the slice's components (called by [`crate::builtin_registry`] when the `ext-d-media` feature is on).
pub(crate) fn register(r: &mut ComponentRegistry, opts: &BuiltinOptions) {
    use assemblyai::AssemblyKind as A;
    use jigsaw::JigsawKind as J;
    for k in [A::Start, A::Poll, A::Subtitles, A::Lemur, A::List, A::Transcriber] {
        r.register(assemblyai::AssemblyAi::new(opts.clone(), k));
    }
    for k in [J::Scraper, J::Search, J::FileRead, J::FileUpload, J::ImageGeneration, J::Nsfw, J::ObjectDetection, J::Sentiment, J::TextToSql, J::Translate, J::Vocr] {
        r.register(jigsaw::JigsawStack::new(opts.clone(), k));
    }
    r.register(misc::VlmRunTranscription::new(opts.clone())).register(misc::EmpirioLabsImageGeneration::new(opts.clone())).register(misc::ConvertAstraToTwelveLabs);
}
