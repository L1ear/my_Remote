//! 「远程音频（扬声器 & 麦克风）」浮层面板（仿 UU 远程双向音频控制中心）。

use super::compact_pill_btn;
use super::popover_shell::{show_popover, PopoverAlign};
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use crate::gui::icons::Icon;
use crate::gui::presenter::truncate_chars;
use crate::gui::state::{HudPopover, UiLocalState};
use crate::gui::theme::*;
use crate::gui::widgets::{self, Lead};
use egui::{vec2, Align, Color32, Frame, Id, Layout, Margin, Rect, Rounding, Sense, Stroke, Ui};
use my_remote_proto::AudioDeviceInfo;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_audio_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let snap = engine.snapshot();
    let local_outputs = snap.local_audio_outputs;
    let local_inputs = snap.local_audio_inputs;
    let sid = info.session_id;

    show_popover(
        ctx,
        popover_id,
        screen,
        hud_rect,
        396.0,
        420.0,
        PopoverAlign::Center,
        9.0,
        |ui, _inner_w| {
            let host_audio = info.audio_state.as_ref();
            let spk_remote_on = host_audio.is_some_and(|a| a.speaker_streaming);
            let spk_active = spk_remote_on && !info.local_audio.local_speaker_muted;
            let mic_active = info.local_audio.mic_enabled && !info.local_audio.mic_muted;

            let (badge_txt, badge_col) = if mic_active && spk_active {
                ("双向通话中", GREEN())
            } else if spk_active {
                ("远端声音已开", CYAN())
            } else if mic_active {
                ("仅麦克风开启", ACCENT_TEXT())
            } else {
                ("已静音", TEXT_3())
            };

            // 顶部标题行
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                        ui_state.hud.set_popover(HudPopover::Audio, false);
                    }
                    if widgets::icon_button(ui, Icon::Refresh, 22.0, TEXT_2(), false)
                        .on_hover_text("刷新本地与远端音频设备列表")
                        .clicked()
                    {
                        engine.send(EngineCommand::RefreshLocalAudioDevices);
                    }
                    widgets::badge(ui, Lead::Dot, badge_txt, badge_col);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(
                            ui,
                            if spk_active { Icon::VolumeOn } else { Icon::VolumeOff },
                            14.0,
                            ACCENT_TEXT(),
                        );
                        widgets::text(ui, "远程音频控制", bold(13.0), TEXT());
                    });
                });
            });

            widgets::divider(ui, 1.0);

            // ── 1. 远端扬声器声音 ──
            let mut remote_spk = spk_remote_on;
            let spk_supported = host_audio.is_none_or(|a| a.speaker_supported);
            ui.add_enabled_ui(spk_supported, |ui| {
                if widgets::toggle_row(
                    ui,
                    if remote_spk { Icon::VolumeOn } else { Icon::VolumeOff },
                    "接收被控端系统声音",
                    Some("48kHz 立体声低延迟 QOA 传输，桌面静音时零流量"),
                    &mut remote_spk,
                )
                .changed()
                {
                    send_audio_patch(engine, sid, |cmd| {
                        if let EngineCommand::SetSessionAudio {
                            remote_speaker_enabled,
                            ..
                        } = cmd
                        {
                            *remote_speaker_enabled = Some(remote_spk);
                        }
                    });
                }
            });

            // 本地音量 + 快捷静音 + 实时电平条
            Frame::none()
                .fill(INSET())
                .stroke(Stroke::new(1.0_f32, BORDER()))
                .rounding(Rounding::same(9.0))
                .inner_margin(Margin::symmetric(10.0, 8.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;

                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let muted = info.local_audio.local_speaker_muted;
                            if compact_pill_btn(
                                ui,
                                if muted { "取消静音" } else { "本地静音" },
                                muted,
                                if muted { AMBER() } else { TEXT_2() },
                            )
                            .clicked()
                            {
                                send_audio_patch(engine, sid, |cmd| {
                                    if let EngineCommand::SetSessionAudio {
                                        local_speaker_muted,
                                        ..
                                    } = cmd
                                    {
                                        *local_speaker_muted = Some(!muted);
                                    }
                                });
                            }
                            widgets::text(
                                ui,
                                &format!("{}%", info.local_audio.speaker_volume),
                                mono(11.0),
                                CYAN(),
                            );
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                widgets::text(ui, "本地播放音量", semibold(11.5), TEXT_2());
                            });
                        });
                    });

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.5, 4.5);
                        let cur_v = info.local_audio.speaker_volume;
                        for pct in [25u8, 50, 75, 100, 125] {
                            if compact_pill_btn(ui, &format!("{pct}%"), cur_v == pct, ACCENT_TEXT())
                                .clicked()
                            {
                                send_audio_patch(engine, sid, |cmd| {
                                    if let EngineCommand::SetSessionAudio {
                                        speaker_volume,
                                        local_speaker_muted,
                                        ..
                                    } = cmd
                                    {
                                        *speaker_volume = Some(pct);
                                        *local_speaker_muted = Some(false);
                                    }
                                });
                            }
                        }
                    });

                    render_level_bar(ui, info.local_audio.speaker_level, CYAN());

                    render_device_cycle_row(
                        ui,
                        "本地输出设备",
                        &local_outputs,
                        info.local_audio.output_device_id.as_deref(),
                        |next_id| {
                            send_audio_patch(engine, sid, |cmd| {
                                if let EngineCommand::SetSessionAudio {
                                    local_output_device_id,
                                    ..
                                } = cmd
                                {
                                    *local_output_device_id = Some(next_id);
                                }
                            });
                        },
                    );
                });

            // 被控端本机静音（UU 核心特性）
            let mut host_muted = host_audio.is_some_and(|a| a.host_speaker_muted);
            let mute_supported = host_audio.is_some_and(|a| a.supports_mute_host_speaker);
            ui.add_enabled_ui(mute_supported && !info.view_only, |ui| {
                if widgets::toggle_row(
                    ui,
                    Icon::VolumeOff,
                    "被控端本机静音（防外放打扰）",
                    Some("静音远端物理扬声器，主控端仍正常收听，断开自动还原"),
                    &mut host_muted,
                )
                .changed()
                {
                    send_audio_patch(engine, sid, |cmd| {
                        if let EngineCommand::SetSessionAudio {
                            mute_host_speaker, ..
                        } = cmd
                        {
                            *mute_host_speaker = Some(host_muted);
                        }
                    });
                }
            });

            widgets::divider(ui, 1.0);

            // ── 2. 本地麦克风透传 ──
            let vmic_ready = host_audio.is_some_and(|a| a.virtual_mic_ready);
            let vmic_installing = host_audio.is_some_and(|a| a.virtual_mic_installing);
            let mut mic_on = info.local_audio.mic_enabled;

            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (mb, mc) = if vmic_installing {
                        ("安装驱动中", AMBER())
                    } else if vmic_ready {
                        ("远端虚拟麦就绪", GREEN())
                    } else {
                        ("未装虚拟麦", AMBER())
                    };
                    widgets::badge(ui, Lead::Dot, mb, mc);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        widgets::icon_at(
                            ui,
                            if mic_active { Icon::MicOn } else { Icon::MicOff },
                            13.5,
                            if mic_active { GREEN() } else { TEXT_2() },
                        );
                        widgets::text(ui, "远程麦克风透传", semibold(12.0), TEXT());
                    });
                });
            });

            if !vmic_ready {
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, alpha(AMBER(), 85)))
                    .rounding(Rounding::same(9.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        widgets::para(
                            ui,
                            "被控端尚未检测到虚拟音频线缆（Windows 推荐免费 VB-Cable，macOS 支持 BlackHole 2ch）。安装后即可将本机麦克风透传给远端微信/游戏/会议应用。",
                            font(11.0),
                            TEXT_2(),
                        );
                        if host_audio.is_none_or(|a| a.can_install_virtual_mic) {
                            ui.add_enabled_ui(!vmic_installing && !info.view_only, |ui| {
                                let label = if vmic_installing {
                                    "正在远端下载并安装 VB-Cable..."
                                } else {
                                    "在远端一键安装虚拟麦克风驱动 (VB-Cable)"
                                };
                                if compact_pill_btn(ui, label, !vmic_installing, ACCENT_TEXT())
                                    .clicked()
                                {
                                    engine.send(EngineCommand::InstallHostVirtualMic(sid));
                                }
                            });
                        }
                    });
            } else {
                ui.add_enabled_ui(!info.view_only, |ui| {
                    if widgets::toggle_row(
                        ui,
                        if mic_on { Icon::MicOn } else { Icon::MicOff },
                        "开启麦克风透传到远端",
                        Some("在远端语音应用中选择「CABLE Output」或虚拟麦克风即可收声"),
                        &mut mic_on,
                    )
                    .changed()
                    {
                        send_audio_patch(engine, sid, |cmd| {
                            if let EngineCommand::SetSessionAudio { mic_enabled, .. } = cmd {
                                *mic_enabled = Some(mic_on);
                            }
                        });
                    }
                });

                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER()))
                    .rounding(Rounding::same(9.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;

                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let m_muted = info.local_audio.mic_muted;
                                if compact_pill_btn(
                                    ui,
                                    if m_muted { "取消闭麦" } else { "临时闭麦" },
                                    m_muted,
                                    if m_muted { AMBER() } else { TEXT_2() },
                                )
                                .clicked()
                                {
                                    send_audio_patch(engine, sid, |cmd| {
                                        if let EngineCommand::SetSessionAudio { mic_muted, .. } =
                                            cmd
                                        {
                                            *mic_muted = Some(!m_muted);
                                        }
                                    });
                                }
                                for gain in [150u8, 125, 100, 75] {
                                    if compact_pill_btn(
                                        ui,
                                        &format!("{gain}%"),
                                        info.local_audio.mic_gain == gain,
                                        GREEN(),
                                    )
                                    .clicked()
                                    {
                                        send_audio_patch(engine, sid, |cmd| {
                                            if let EngineCommand::SetSessionAudio {
                                                mic_gain,
                                                ..
                                            } = cmd
                                            {
                                                *mic_gain = Some(gain);
                                            }
                                        });
                                    }
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::text(ui, "增益", font(11.0), TEXT_2());
                                });
                            });
                        });

                        render_level_bar(ui, info.local_audio.mic_level, GREEN());

                        render_device_cycle_row(
                            ui,
                            "本地麦克风",
                            &local_inputs,
                            info.local_audio.input_device_id.as_deref(),
                            |next_id| {
                                send_audio_patch(engine, sid, |cmd| {
                                    if let EngineCommand::SetSessionAudio {
                                        local_input_device_id,
                                        ..
                                    } = cmd
                                    {
                                        *local_input_device_id = Some(next_id);
                                    }
                                });
                            },
                        );

                        if let Some(ha) = host_audio {
                            if !ha.host_mic_targets.is_empty() {
                                render_device_cycle_row(
                                    ui,
                                    "远端虚拟麦目标",
                                    &ha.host_mic_targets,
                                    ha.selected_host_mic_target_id.as_deref(),
                                    |next_id| {
                                        send_audio_patch(engine, sid, |cmd| {
                                            if let EngineCommand::SetSessionAudio {
                                                host_mic_device_id,
                                                ..
                                            } = cmd
                                            {
                                                *host_mic_device_id = Some(next_id);
                                            }
                                        });
                                    },
                                );
                            }
                        }
                    });
            }

            if let Some(notice) = host_audio.and_then(|a| a.last_notice.as_deref()) {
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, alpha(CYAN(), 75)))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(9.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        widgets::para(ui, notice, font(11.0), TEXT_2());
                    });
            }
        },
    );
}

fn send_audio_patch(engine: &EngineHandle, session_id: u64, mutate: impl FnOnce(&mut EngineCommand)) {
    let mut cmd = EngineCommand::SetSessionAudio {
        session_id,
        remote_speaker_enabled: None,
        mute_host_speaker: None,
        local_speaker_muted: None,
        speaker_volume: None,
        local_output_device_id: None,
        mic_enabled: None,
        mic_muted: None,
        mic_gain: None,
        local_input_device_id: None,
        host_mic_device_id: None,
    };
    mutate(&mut cmd);
    engine.send(cmd);
}

fn render_level_bar(ui: &mut Ui, level: f32, color: Color32) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 5.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, Rounding::same(2.5), hl(18));
        let clamped = level.clamp(0.0, 1.0);
        if clamped > 0.01 {
            let fill_w = (rect.width() * clamped).max(4.0);
            let fill_r = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
            p.rect_filled(fill_r, Rounding::same(2.5), color);
        }
    }
}

fn render_device_cycle_row(
    ui: &mut Ui,
    label: &str,
    devices: &[AudioDeviceInfo],
    selected_id: Option<&str>,
    on_select: impl FnOnce(Option<String>),
) {
    let cur_name = selected_id
        .and_then(|id| devices.iter().find(|d| d.id == id))
        .map(|d| d.name.as_str())
        .unwrap_or("跟随系统默认");
    let display = truncate_chars(cur_name, 22);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let btn = compact_pill_btn(
                ui,
                &display,
                selected_id.is_some(),
                if selected_id.is_some() {
                    ACCENT_TEXT()
                } else {
                    TEXT_2()
                },
            );
            if btn.clicked() && !devices.is_empty() {
                // 在「默认 -> dev[0] -> dev[1] -> ... -> 默认」间点击循环切换，简洁零遮挡
                let next = match selected_id {
                    None => Some(devices[0].id.clone()),
                    Some(cur) => match devices.iter().position(|d| d.id == cur) {
                        Some(idx) if idx + 1 < devices.len() => Some(devices[idx + 1].id.clone()),
                        _ => None,
                    },
                };
                on_select(next);
            }
            widgets::tip(
                btn,
                &format!("当前：{cur_name}（点击切换下一个可用音频设备，共 {} 个）", devices.len()),
                None,
            );
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                widgets::text(ui, label, font(11.0), TEXT_3());
            });
        });
    });
}
