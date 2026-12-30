//! デバイスを開かない共通レンダラー。出力は premultiplied RGBA8 の `Canvas`。
pub mod agents;
pub mod aircraft;
pub mod alert;
pub mod canvas;
pub mod chart;
pub mod daidai;
pub mod geo;
pub mod glitch;
pub mod llm;
pub mod menu;
pub mod notice;
pub mod photo;
pub mod photo_layout;
pub mod photo_screen;
pub mod printer;
pub mod room;
pub mod sample;
pub mod screens;
pub mod status;
pub mod text;
pub mod trip_card;

pub use canvas::Canvas;
pub use text::TextEngine;
pub use tiny_skia::Pixmap;
