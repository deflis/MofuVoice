//! Asymmetric STFT with a sequential delay of one synthesis window.
//!
//! The engine owns absolute time, input history, FFT placement, overlap-add,
//! and delivery. Analysis owns multiresolution observations and input tracks.
//! Path A owns ROI synthesis and its synthesis phase. Path B owns harmonic
//! regression, difference synthesis, and its synthesis phase. Envelope owns
//! True Envelope and its work buffers. Each implementation preallocates its
//! state and receives the same immutable frame view. Online coordinates them
//! through the engine's FrameProcessor interface.

#![allow(dead_code)] // Internal DSP APIs are exercised from adjacent unit tests.

pub(crate) mod analysis;
pub(crate) mod api;
pub(crate) mod engine;
pub(crate) mod envelope;
mod fifo;
pub(crate) mod online;
pub(crate) mod path_a;
pub(crate) mod path_b;
pub(crate) mod time;
mod window;

#[cfg(test)]
mod evaluation;
#[cfg(test)]
mod tests;
