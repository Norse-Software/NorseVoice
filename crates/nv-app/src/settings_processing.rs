//! Settings › Processing card: active compute device, detected GPUs, "Use GPU" (Auto | Off),
//! and "Try GPU again" when the `gpu.compute` RustGuard breaker has tripped (T1 UI, D17.28,
//! D17.32).

use crate::look::{self, Palette, RADIUS_SM};
use crate::widgets::{self, Tone};
use eframe::egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Role, Ui, UiBuilder};
use nv_ipc::{GpuDevice, ProcessingStatus, UseGpu};

/// UI state for Settings › Processing.
#[derive(Clone, Debug, Default)]
pub struct ProcessingUiState {
    /// Latest status from `processing-status` / `processing-set-gpu`.
    pub status: Option<ProcessingStatus>,
    /// Short status message after changing GPU settings.
    pub note: Option<String>,
}

/// User actions emitted by the Processing settings card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessingAction {
    /// Switch `"Use GPU"` between `Auto` and `Off`.
    SetUseGpu(UseGpu),
    /// Reset the `gpu.compute` RustGuard breaker (`"Try GPU again"`).
    RetryGpu,
}

/// Formats VRAM in MB into a compact, human-readable string.
pub fn format_vram(total_mb: u64, free_mb: Option<u64>) -> String {
    let fmt = |mb: u64| {
        if mb >= 1024 {
            format!("{:.1} GB", mb as f64 / 1024.0)
        } else {
            format!("{mb} MB")
        }
    };
    match free_mb {
        Some(free) => format!("{} VRAM ({} free)", fmt(total_mb), fmt(free)),
        None => format!("{} VRAM", fmt(total_mb)),
    }
}

fn backend_label(backend: &str) -> &str {
    match backend {
        "vulkan" => "Vulkan",
        "cuda" => "CUDA",
        "cpu" => "CPU",
        other => other,
    }
}

/// Whether jobs may use this GPU now. Only transcription can: the service says it is available,
/// not that a job runs on it (live processing and Enhance stay on the CPU), so the card says
/// "Available", never "In use" (F10).
fn is_device_in_use(status: &ProcessingStatus, dev: &GpuDevice, index: usize) -> bool {
    if !status.gpu.available {
        return false;
    }
    if let Some(active) = status.gpu.device.as_deref() {
        return active.contains(&dev.name);
    }
    index == 0
}

/// Draws the Processing card in Settings.
pub fn card(
    ui: &mut Ui,
    pal: &Palette,
    online: bool,
    state: &ProcessingUiState,
    actions: &mut Vec<ProcessingAction>,
) {
    widgets::card(ui, pal, |ui| {
        ui.set_width(look::settings_card_inner_width(ui));
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Processing"),
            |ui| {
                widgets::card_title(ui, pal, "Processing", true);
                if !online {
                    ui.label(
                        RichText::new(
                            "Start or connect to norse-voiced to configure GPU and processing.",
                        )
                        .size(12.0)
                        .color(pal.text_dim),
                    );
                    widgets::group_bounds(ui, ui.min_rect());
                    return;
                }
                let Some(st) = &state.status else {
                    ui.label(
                        RichText::new("Loading processing status\u{2026}")
                            .size(12.0)
                            .color(pal.text_dim),
                    );
                    widgets::group_bounds(ui, ui.min_rect());
                    return;
                };
                let gpu = &st.gpu;

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Use GPU").color(pal.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut sel = match gpu.use_gpu {
                            UseGpu::Auto => 0,
                            UseGpu::Off => 1,
                        };
                        let seg = ui
                            .scope_builder(
                                UiBuilder::new()
                                    .accessibility_role(Role::RadioGroup)
                                    .accessibility_label("Use GPU"),
                                |ui| widgets::segmented(ui, pal, &mut sel, &["Auto", "Off"], true),
                            )
                            .inner;
                        if seg.changed() {
                            let next = if sel == 0 { UseGpu::Auto } else { UseGpu::Off };
                            actions.push(ProcessingAction::SetUseGpu(next));
                        }
                    });
                });
                ui.label(
                    RichText::new(
                        "Transcription can use Vulkan when a supported GPU has enough free \
                         memory. Live voice processing and Enhance run on the CPU.",
                    )
                    .size(11.5)
                    .color(pal.text_dim),
                );

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Transcription device").color(pal.text));
                    if gpu.available {
                        let label = gpu.device.as_deref().unwrap_or("GPU");
                        widgets::badge(ui, pal, label, Tone::Success);
                    } else {
                        widgets::badge(ui, pal, "CPU", Tone::Neutral);
                    }
                });
                if !gpu.available
                    && let Some(reason) = gpu.reason.as_deref().filter(|s| !s.trim().is_empty())
                {
                    ui.label(RichText::new(reason).size(11.5).color(if gpu.tripped {
                        pal.warning
                    } else {
                        pal.text_dim
                    }));
                }

                if gpu.tripped {
                    ui.add_space(8.0);
                    Frame::NONE
                        .fill(pal.raised)
                        .corner_radius(CornerRadius::same(RADIUS_SM))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(
                                        "The GPU safety breaker tripped after repeated errors.",
                                    )
                                    .size(12.0)
                                    .color(pal.warning),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if look::action_button(ui, pal, "Try GPU again").clicked() {
                                        actions.push(ProcessingAction::RetryGpu);
                                    }
                                });
                            });
                        });
                }

                ui.add_space(10.0);
                if gpu.devices.is_empty() {
                    let msg = if gpu.probed {
                        "No Vulkan GPU devices detected."
                    } else {
                        "GPUs are probed automatically when the first processing job starts."
                    };
                    ui.label(RichText::new(msg).size(11.5).color(pal.text_dim));
                } else {
                    ui.label(
                        RichText::new("Detected GPUs")
                            .size(12.0)
                            .strong()
                            .color(pal.text_dim),
                    );
                    ui.add_space(4.0);
                    for (idx, dev) in gpu.devices.iter().enumerate() {
                        let in_use = is_device_in_use(st, dev, idx);
                        let fill = if in_use { pal.raised } else { pal.well };
                        Frame::NONE
                            .fill(fill)
                            .corner_radius(CornerRadius::same(RADIUS_SM))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.scope_builder(
                                    UiBuilder::new()
                                        .accessibility_role(Role::Group)
                                        .accessibility_label(format!("GPU device {}", dev.name)),
                                    |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(&dev.name).strong().color(pal.text),
                                            );
                                            widgets::badge(
                                                ui,
                                                pal,
                                                backend_label(&dev.backend),
                                                Tone::Neutral,
                                            );
                                            if in_use {
                                                widgets::badge(ui, pal, "Available", Tone::Success);
                                            }
                                        });
                                        ui.label(
                                            RichText::new(format_vram(
                                                dev.vram_total_mb,
                                                dev.vram_free_mb,
                                            ))
                                            .size(11.5)
                                            .color(pal.text_dim),
                                        );
                                        widgets::group_bounds(ui, ui.min_rect());
                                    },
                                );
                            });
                        ui.add_space(4.0);
                    }
                }

                if !st.worker.available
                    && let Some(reason) = st.worker.reason.as_deref()
                {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Worker unavailable: {reason}"))
                            .size(11.5)
                            .color(pal.warning),
                    );
                }

                if let Some(note) = &state.note {
                    ui.add_space(4.0);
                    ui.label(RichText::new(note).size(11.5).color(pal.text_dim));
                }
                widgets::group_bounds(ui, ui.min_rect());
            },
        );
    });
}
