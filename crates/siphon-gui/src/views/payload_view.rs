use crate::icons::{IconKind, icon};
use crate::state::{InputTarget, Message, PayloadDumperState, PayloadPartitionStatus};
use crate::theme::{
    FONT_MEDIUM, FONT_MONO, FONT_MONO_BOLD, FONT_REGULAR, FONT_SEMIBOLD, SiphonPalette,
    checkbox_style, clean_scrollable_style, danger_solid_btn_style, hairline_rule_style, input_style,
    outline_btn_style, panel_style, primary_btn_style, progress_style, subtle_btn_style,
};
use iced::widget::{
    button, checkbox, column, container, mouse_area, progress_bar, row, rule, scrollable, space,
    text, text_input, toggler,
};
use iced::{Alignment, Color, Element, Length};
use siphon_core::{format_bytes, format_speed};
use siphon_payload::is_common_root_partition;

pub fn payload_source_input_id() -> iced::widget::Id {
    iced::widget::Id::new("siphon-payload-source")
}

fn wrap_input<'a>(
    input: impl Into<Element<'a, Message>>,
    target: InputTarget,
) -> Element<'a, Message> {
    mouse_area(input)
        .on_release(Message::FocusInputTarget(target))
        .on_right_press(Message::OpenInputContextMenu(target))
        .into()
}

pub fn view<'a>(state: &'a PayloadDumperState, palette: SiphonPalette) -> Element<'a, Message> {
    let busy = state.inspecting || state.extracting;

    // 1. Clean Page Header (exact [24, 28] grid alignment across all Siphon views)
    let header = row![
        column![
            text("ROM / Payload 解包")
                .size(22)
                .font(FONT_SEMIBOLD)
                .color(palette.text_primary),
            text("解析本地或远程 ROM / OTA 包，无需整包下载即可按需提取指定镜像")
                .size(13)
                .font(FONT_REGULAR)
                .color(palette.text_secondary),
        ]
        .spacing(4)
        .width(Length::Fill),
        button(
            container(
                row![
                    icon(IconKind::Folder, 14.0, palette.text_secondary),
                    text("打开输出目录")
                        .size(13)
                        .font(FONT_REGULAR)
                        .wrapping(text::Wrapping::None),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .height(Length::Fixed(32.0))
        .padding([0, 12])
        .style(outline_btn_style(palette))
        .on_press(Message::PayloadOpenOutputDir),
    ]
    .spacing(12)
    .align_y(Alignment::Center);

    // 2. Unified Source & Options Card (spacious 2-row layout, zero crowding)
    let mut source_input = text_input(
        "粘贴远程 ROM / OTA 直链（.zip / payload.bin），或选择本地文件",
        &state.source_input,
    )
    .id(payload_source_input_id())
    .font(FONT_MONO)
    .size(13)
    .padding([8, 12])
    .width(Length::Fill)
    .style(input_style(palette));
    if !busy {
        source_input = source_input
            .on_input(Message::PayloadSourceChanged)
            .on_submit(Message::PayloadInspect);
    }

    let can_inspect = !busy && !state.source_input.trim().is_empty();

    let mut pick_file_btn = button(
        container(
            row![
                icon(
                    IconKind::Folder,
                    14.0,
                    if busy {
                        palette.text_muted
                    } else {
                        palette.text_secondary
                    },
                ),
                text("本地文件")
                    .size(13)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .height(Length::Fill)
        .align_y(Alignment::Center),
    )
    .height(Length::Fixed(36.0))
    .padding([0, 14])
    .style(outline_btn_style(palette));
    if !busy {
        pick_file_btn = pick_file_btn.on_press(Message::PayloadPickLocalFile);
    }

    let inspect_btn = button(
        container(
            row![
                icon(
                    if state.inspecting {
                        IconKind::Refresh
                    } else {
                        IconKind::Firmware
                    },
                    14.0,
                    if can_inspect {
                        palette.cta_text
                    } else {
                        palette.text_muted
                    },
                ),
                text(if state.inspecting {
                    "解析中..."
                } else {
                    "解析镜像"
                })
                .size(13)
                .font(FONT_MEDIUM)
                .wrapping(text::Wrapping::None),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .height(Length::Fill)
        .align_y(Alignment::Center),
    )
    .height(Length::Fixed(36.0))
    .padding([0, 16])
    .style(primary_btn_style(palette))
    .on_press_maybe(can_inspect.then_some(Message::PayloadInspect));

    let mut out_dir_input = text_input("镜像输出目录", &state.output_dir)
        .font(FONT_MONO)
        .size(12)
        .padding([6, 10])
        .width(Length::Fill)
        .style(input_style(palette));
    if !state.extracting {
        out_dir_input = out_dir_input.on_input(Message::PayloadOutputDirChanged);
    }

    let mut browse_out_btn = button(
        container(
            text("浏览")
                .size(12)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None),
        )
        .height(Length::Fill)
        .align_y(Alignment::Center),
    )
    .height(Length::Fixed(32.0))
    .padding([0, 12])
    .style(outline_btn_style(palette));
    if !state.extracting {
        browse_out_btn = browse_out_btn.on_press(Message::PayloadBrowseOutputDir);
    }

    let conc_btn = |n: usize| {
        let active = state.concurrency == n;
        let mut b = button(
            text(n.to_string())
                .size(12)
                .font(if active { FONT_MONO_BOLD } else { FONT_MONO })
                .wrapping(text::Wrapping::None),
        )
        .padding([4, 9])
        .style(subtle_btn_style(palette, active));
        if !state.extracting {
            b = b.on_press(Message::PayloadSetConcurrency(n));
        }
        b
    };

    let mut sha_toggler = toggler(state.verify_sha256).size(16);
    if !state.extracting {
        sha_toggler = sha_toggler.on_toggle(Message::PayloadToggleVerifySha256);
    }

    let mut source_card_col = column![
        row![
            wrap_input(source_input, InputTarget::PayloadSource),
            pick_file_btn,
            inspect_btn,
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        row![
            text("输出至")
                .size(12)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(palette.text_muted),
            wrap_input(out_dir_input, InputTarget::PayloadOutputDir),
            browse_out_btn,
            container(rule::vertical(1).style(hairline_rule_style(palette)))
                .height(Length::Fixed(18.0))
                .padding([0, 4]),
            text("线程")
                .size(12)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(palette.text_muted),
            container(row![conc_btn(2), conc_btn(4), conc_btn(8)].spacing(2))
                .padding(2)
                .style(panel_style(palette.bg_input, Some(palette.hairline), 8.0)),
            container(rule::vertical(1).style(hairline_rule_style(palette)))
                .height(Length::Fixed(18.0))
                .padding([0, 4]),
            row![
                text("校验")
                    .size(12)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None)
                    .color(palette.text_muted),
                sha_toggler,
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(12);

    if let Some(err) = &state.inspect_error {
        source_card_col = source_card_col.push(
            container(
                text(err)
                    .size(12)
                    .font(FONT_REGULAR)
                    .color(palette.err),
            )
            .width(Length::Fill)
            .padding([8, 12])
            .style(panel_style(palette.err_soft, Some(palette.err), 8.0)),
        );
    }

    let source_card = container(source_card_col)
        .width(Length::Fill)
        .padding([16, 16])
        .style(panel_style(palette.bg_card, Some(palette.hairline), 12.0));

    // 3. Main Workspace Body
    let body: Element<'a, Message> = if let Some(info) = &state.info {
        let is_rom_zip = info.is_rom_zip_entries();
        let q = state.search.trim().to_ascii_lowercase();
        let image_count = state.rows.iter().filter(|r| r.meta.is_image).count();
        let filter_images_only = is_rom_zip && state.images_only && image_count > 0;

        let selected_count = state.rows.iter().filter(|r| r.selected).count();
        let selected_output_bytes: u64 = state
            .rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.meta.size_bytes)
            .sum();
        let selected_download_bytes: u64 = state
            .rows
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.meta.download_bytes)
            .sum();

        // Quiet borderless package summary strip (no extra stacked card!)
        let short_tag = match (info.is_remote, is_rom_zip) {
            (true, true) => "远程 ROM ZIP",
            (false, true) => "本地 ROM ZIP",
            (true, false) => "远程 OTA",
            (false, false) => "本地 OTA",
        };
        let mut meta_pieces = Vec::new();
        if is_rom_zip {
            meta_pieces.push(format!("{} 个镜像 / 共 {} 项", image_count, info.partitions.len()));
        } else {
            meta_pieces.push(format!("{} 个分区", info.partitions.len()));
        }
        meta_pieces.push(format_bytes(info.archive_total_bytes));
        if info.is_incremental() {
            meta_pieces.push("增量包（部分不可提取）".to_string());
        }
        if let Some(spl) = &info.security_patch_level {
            meta_pieces.push(format!("补丁 {spl}"));
        }

        let mut summary_strip = row![
            container(
                text(short_tag)
                    .size(11)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None)
                    .color(if info.is_remote {
                        palette.accent
                    } else {
                        palette.text_secondary
                    }),
            )
            .padding([3, 8])
            .style(panel_style(
                if info.is_remote {
                    palette.accent_soft
                } else {
                    palette.bg_raised
                },
                None,
                6.0,
            )),
            text(meta_pieces.join(" · "))
                .size(12)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(palette.text_secondary),
            space::horizontal(),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        if info.is_remote && selected_count > 0 && info.archive_total_bytes > 0 {
            let saved = info
                .archive_total_bytes
                .saturating_sub(selected_download_bytes);
            let savings_pct =
                ((saved as f64 / info.archive_total_bytes as f64) * 100.0).clamp(0.0, 99.9);
            summary_strip = summary_strip.push(
                text(format!(
                    "仅拉取 {} · 省流 {:.1}%",
                    format_bytes(selected_download_bytes),
                    savings_pct
                ))
                .size(12)
                .font(FONT_MONO_BOLD)
                .wrapping(text::Wrapping::None)
                .color(palette.ok),
            );
        }

        // Uncluttered Toolbar (compact, balanced, never overflows)
        let search_input = wrap_input(
            text_input("搜索镜像名...", &state.search)
                .on_input(Message::PayloadSearchChanged)
                .font(FONT_REGULAR)
                .size(12)
                .padding([6, 10])
                .width(Length::Fixed(180.0))
                .style(input_style(palette)),
            InputTarget::PayloadSearch,
        );

        let has_root_parts = state
            .rows
            .iter()
            .any(|r| is_common_root_partition(&r.meta.name));

        let quiet_action = |label: &'static str, msg: Option<Message>| {
            button(
                text(label)
                    .size(12)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None),
            )
            .padding([5, 10])
            .style(subtle_btn_style(palette, false))
            .on_press_maybe(msg)
        };

        let root_btn = button(
            row![
                icon(
                    IconKind::Bolt,
                    12.0,
                    if has_root_parts && !state.extracting {
                        palette.accent
                    } else {
                        palette.text_muted
                    },
                ),
                text("Root 常用")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
        )
        .padding([5, 10])
        .style(subtle_btn_style(palette, false))
        .on_press_maybe((!state.extracting && has_root_parts).then_some(Message::PayloadSelectRootPreset));

        let action_btn: Element<'a, Message> = if state.extracting {
            button(
                container(
                    row![
                        icon(IconKind::Close, 12.0, Color::WHITE),
                        text("停止提取")
                            .size(13)
                            .font(FONT_MEDIUM)
                            .wrapping(text::Wrapping::None),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .height(Length::Fixed(32.0))
            .padding([0, 14])
            .style(danger_solid_btn_style(palette))
            .on_press(Message::PayloadCancelExtract)
            .into()
        } else {
            let can_extract = selected_count > 0 && !state.output_dir.trim().is_empty();
            button(
                container(
                    row![
                        icon(
                            IconKind::Downloading,
                            13.0,
                            if can_extract {
                                palette.cta_text
                            } else {
                                palette.text_muted
                            },
                        ),
                        text(format!("提取镜像 ({selected_count})"))
                            .size(13)
                            .font(FONT_MEDIUM)
                            .wrapping(text::Wrapping::None),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .height(Length::Fixed(32.0))
            .padding([0, 14])
            .style(primary_btn_style(palette))
            .on_press_maybe(can_extract.then_some(Message::PayloadStartExtract))
            .into()
        };

        let mut toolbar = row![search_input].spacing(8).align_y(Alignment::Center);

        if is_rom_zip && image_count > 0 && image_count < state.rows.len() {
            let img_only_btn = |label: String, active: bool, val: bool| {
                button(
                    text(label)
                        .size(12)
                        .font(if active { FONT_MEDIUM } else { FONT_REGULAR })
                        .wrapping(text::Wrapping::None),
                )
                .padding([4, 8])
                .style(subtle_btn_style(palette, active))
                .on_press(Message::PayloadToggleImagesOnly(val))
            };
            toolbar = toolbar.push(
                container(
                    row![
                        img_only_btn(format!("仅镜像 ({image_count})"), state.images_only, true),
                        img_only_btn(
                            format!("全部 ({})", state.rows.len()),
                            !state.images_only,
                            false,
                        ),
                    ]
                    .spacing(2),
                )
                .padding(2)
                .style(panel_style(palette.bg_input, Some(palette.hairline), 8.0)),
            );
        }

        toolbar = toolbar
            .push(root_btn)
            .push(quiet_action(
                "全选",
                (!state.extracting).then_some(Message::PayloadSelectAllVisible(true)),
            ))
            .push(quiet_action(
                "清空",
                (!state.extracting).then_some(Message::PayloadSelectAllVisible(false)),
            ))
            .push(space::horizontal())
            .push(
                text(format!(
                    "已选 {} · {}",
                    selected_count,
                    format_bytes(selected_output_bytes)
                ))
                .size(12)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(palette.text_muted),
            )
            .push(action_btn);

        // Compute overall progress metrics
        let mut active_parts = 0usize;
        let mut finished_parts = 0usize;
        let mut failed_parts = 0usize;
        let mut total_fetch_target = 0u64;
        let mut total_fetched_now = 0u64;
        let mut live_speed = 0u64;
        for r in &state.rows {
            match &r.status {
                PayloadPartitionStatus::Idle => {}
                PayloadPartitionStatus::Queued => {
                    active_parts += 1;
                    total_fetch_target = total_fetch_target.saturating_add(r.meta.download_bytes);
                }
                PayloadPartitionStatus::Extracting {
                    bytes_fetched,
                    total_download_bytes,
                    speed_bps,
                    ..
                } => {
                    active_parts += 1;
                    total_fetch_target = total_fetch_target.saturating_add(*total_download_bytes);
                    total_fetched_now = total_fetched_now.saturating_add(*bytes_fetched);
                    live_speed = live_speed.saturating_add(*speed_bps);
                }
                PayloadPartitionStatus::Verifying => {
                    active_parts += 1;
                    total_fetch_target = total_fetch_target.saturating_add(r.meta.download_bytes);
                    total_fetched_now = total_fetched_now.saturating_add(r.meta.download_bytes);
                }
                PayloadPartitionStatus::Done { .. } => {
                    active_parts += 1;
                    finished_parts += 1;
                    total_fetch_target = total_fetch_target.saturating_add(r.meta.download_bytes);
                    total_fetched_now = total_fetched_now.saturating_add(r.meta.download_bytes);
                }
                PayloadPartitionStatus::Failed(_) => {
                    active_parts += 1;
                    failed_parts += 1;
                }
            }
        }

        let mut table_card_col = column![
            container(toolbar).padding([12, 16]),
            rule::horizontal(1).style(hairline_rule_style(palette)),
        ]
        .height(Length::Fill);

        // Unified inline progress strip (no nested bordered card)
        if active_parts > 0 || state.last_cancelled {
            let ratio = if total_fetch_target > 0 {
                (total_fetched_now as f32 / total_fetch_target as f32).clamp(0.0, 1.0)
            } else if active_parts > 0 {
                ((finished_parts + failed_parts) as f32 / active_parts as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_color = if state.cancelling || state.last_cancelled {
                palette.warn
            } else if !state.extracting && failed_parts > 0 && finished_parts == 0 {
                palette.err
            } else if !state.extracting && failed_parts == 0 {
                palette.ok
            } else {
                palette.accent
            };

            let (status_summary, status_color) = if state.cancelling {
                ("正在停止提取并清理未完成镜像...".to_string(), palette.warn)
            } else if state.extracting {
                (
                    format!(
                        "正在提取 {}/{} · {} / {} · {}",
                        finished_parts,
                        active_parts,
                        format_bytes(total_fetched_now),
                        format_bytes(total_fetch_target),
                        if live_speed > 0 {
                            format_speed(live_speed)
                        } else {
                            "准备中".to_string()
                        }
                    ),
                    palette.text_primary,
                )
            } else if state.last_cancelled {
                (
                    if finished_parts > 0 {
                        format!("已取消 · 已完成 {finished_parts} 项")
                    } else {
                        "已取消提取".to_string()
                    },
                    palette.warn,
                )
            } else if failed_parts > 0 {
                (
                    format!("提取结束 · 成功 {finished_parts} · 失败 {failed_parts}"),
                    palette.warn,
                )
            } else {
                (
                    format!("全部完成 · 共 {finished_parts} 个镜像已写入 {}", state.output_dir),
                    palette.ok,
                )
            };

            let mut progress_header = row![
                container(
                    text(status_summary)
                        .size(12)
                        .font(FONT_MEDIUM)
                        .wrapping(text::Wrapping::None)
                        .color(status_color),
                )
                .width(Length::Fill)
                .clip(true),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if active_parts > 0 {
                progress_header = progress_header.push(
                    text(format!("{:.0}%", ratio * 100.0))
                        .size(12)
                        .font(FONT_MONO_BOLD)
                        .wrapping(text::Wrapping::None)
                        .color(bar_color),
                );
            }

            if !state.extracting && finished_parts > 0 {
                progress_header = progress_header.push(
                    button(
                        text("打开目录")
                            .size(12)
                            .font(FONT_REGULAR)
                            .wrapping(text::Wrapping::None),
                    )
                    .padding([3, 8])
                    .style(outline_btn_style(palette))
                    .on_press(Message::PayloadOpenOutputDir),
                );
            }

            let mut progress_col = column![progress_header].spacing(6);
            if active_parts > 0 {
                progress_col = progress_col.push(
                    progress_bar(0.0..=1.0, ratio)
                        .girth(3.0)
                        .style(progress_style(palette, bar_color)),
                );
            }

            table_card_col = table_card_col
                .push(
                    container(progress_col)
                        .width(Length::Fill)
                        .padding([10, 16])
                        .style(panel_style(palette.bg_input, None, 0.0)),
                )
                .push(rule::horizontal(1).style(hairline_rule_style(palette)));
        }

        // Crisp flat table header
        let col_header = container(
            row![
                space::horizontal().width(28),
                text(if is_rom_zip { "镜像 / 文件" } else { "分区镜像" })
                    .size(12)
                    .font(FONT_MEDIUM)
                    .color(palette.text_muted)
                    .width(Length::FillPortion(3)),
                text("格式")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .color(palette.text_muted)
                    .width(Length::Fixed(88.0)),
                text("拉取")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .color(palette.text_muted)
                    .width(Length::Fixed(84.0)),
                text("输出")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .color(palette.text_muted)
                    .width(Length::Fixed(84.0)),
                text("状态")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .color(palette.text_muted)
                    .width(Length::Fixed(200.0)),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        )
        .padding([8, 16]);

        table_card_col = table_card_col
            .push(col_header)
            .push(rule::horizontal(1).style(hairline_rule_style(palette)));

        // Flat hairline rows (zero nested boxes!)
        let mut rows_col = column![];
        let mut visible_count = 0usize;

        for r in &state.rows {
            if filter_images_only && !r.meta.is_image {
                continue;
            }
            if !q.is_empty()
                && !r.meta.display_filename.to_ascii_lowercase().contains(&q)
                && !r.meta.name.to_ascii_lowercase().contains(&q)
                && !r.meta.codecs.to_ascii_lowercase().contains(&q)
            {
                continue;
            }
            if visible_count > 0 {
                rows_col = rows_col.push(rule::horizontal(1).style(hairline_rule_style(palette)));
            }
            visible_count += 1;

            let part_name = r.meta.name.clone();
            let mut chk = checkbox(r.selected)
                .size(16)
                .style(checkbox_style(palette, false));
            if !state.extracting {
                chk = chk.on_toggle(move |_| Message::PayloadTogglePartition(part_name.clone()));
            }

            let is_root = is_common_root_partition(&r.meta.name);
            let mut title_row = row![
                text(&r.meta.display_filename)
                    .size(13)
                    .font(if r.selected { FONT_MEDIUM } else { FONT_REGULAR })
                    .wrapping(text::Wrapping::None)
                    .color(palette.text_primary),
            ]
            .spacing(6)
            .align_y(Alignment::Center);

            if is_root {
                title_row = title_row.push(
                    container(
                        text("ROOT")
                            .size(10)
                            .font(FONT_MONO_BOLD)
                            .wrapping(text::Wrapping::None)
                            .color(palette.accent),
                    )
                    .padding([1, 5])
                    .style(panel_style(palette.accent_soft, None, 4.0)),
                );
            }
            if r.meta.unsupported_ops > 0 {
                title_row = title_row.push(
                    container(
                        text(if is_rom_zip { "不支持压缩" } else { "增量" })
                            .size(10)
                            .font(FONT_MEDIUM)
                            .wrapping(text::Wrapping::None)
                            .color(palette.warn),
                    )
                    .padding([1, 5])
                    .style(panel_style(palette.warn_soft, None, 4.0)),
                );
            }

            let name_col = container(title_row)
                .width(Length::FillPortion(3))
                .clip(true);

            let codec_cell = container(
                text(&r.meta.codecs)
                    .size(12)
                    .font(FONT_MONO)
                    .wrapping(text::Wrapping::None)
                    .color(palette.text_muted),
            )
            .width(Length::Fixed(88.0))
            .clip(true);

            let fetch_cell = text(format_bytes(r.meta.download_bytes))
                .size(12)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(palette.text_secondary)
                .width(Length::Fixed(84.0));

            let size_cell = text(format_bytes(r.meta.size_bytes))
                .size(12)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(palette.text_primary)
                .width(Length::Fixed(84.0));

            let status_cell: Element<'a, Message> = match &r.status {
                PayloadPartitionStatus::Idle => text(if r.selected { "已选" } else { "—" })
                    .size(12)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None)
                    .color(if r.selected {
                        palette.text_secondary
                    } else {
                        palette.text_muted
                    })
                    .into(),
                PayloadPartitionStatus::Queued => text("等待中")
                    .size(12)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None)
                    .color(palette.text_secondary)
                    .into(),
                PayloadPartitionStatus::Extracting {
                    done_ops,
                    total_ops,
                    bytes_fetched,
                    total_download_bytes,
                    speed_bps,
                } => {
                    let ratio = if *total_download_bytes > 0 {
                        (*bytes_fetched as f32 / *total_download_bytes as f32).clamp(0.0, 1.0)
                    } else if *total_ops > 0 {
                        (*done_ops as f32 / *total_ops as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let speed_label = if *speed_bps > 0 {
                        format!(" · {}", format_speed(*speed_bps))
                    } else {
                        String::new()
                    };
                    column![
                        text(format!("{:.0}%{speed_label}", ratio * 100.0))
                            .size(11)
                            .font(FONT_MONO)
                            .wrapping(text::Wrapping::None)
                            .color(palette.accent),
                        progress_bar(0.0..=1.0, ratio)
                            .girth(3.0)
                            .style(progress_style(palette, palette.accent)),
                    ]
                    .spacing(4)
                    .into()
                }
                PayloadPartitionStatus::Verifying => text("校验中...")
                    .size(12)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None)
                    .color(palette.accent)
                    .into(),
                PayloadPartitionStatus::Done {
                    output_path,
                    verified,
                    elapsed_ms,
                } => {
                    let badge = match verified {
                        Some(true) => "校验通过",
                        Some(false) => "校验失败",
                        None => "已完成",
                    };
                    let secs = (*elapsed_ms as f64) / 1000.0;
                    row![
                        text(format!("{badge} · {secs:.1}s"))
                            .size(12)
                            .font(FONT_MONO)
                            .wrapping(text::Wrapping::None)
                            .color(palette.ok),
                        space::horizontal(),
                        button(
                            text("定位")
                                .size(12)
                                .font(FONT_REGULAR)
                                .wrapping(text::Wrapping::None),
                        )
                        .padding([2, 8])
                        .style(outline_btn_style(palette))
                        .on_press(Message::PayloadRevealOutputFile(output_path.clone())),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .into()
                }
                PayloadPartitionStatus::Failed(err) => container(
                    text(err)
                        .size(12)
                        .font(FONT_REGULAR)
                        .color(palette.err),
                )
                .clip(true)
                .into(),
            };

            let status_box = container(status_cell)
                .width(Length::Fixed(200.0))
                .clip(true);

            let row_bg = match &r.status {
                PayloadPartitionStatus::Extracting { .. } | PayloadPartitionStatus::Verifying => {
                    palette.accent_soft
                }
                _ if r.selected => Color {
                    a: if palette.is_dark { 0.45 } else { 0.65 },
                    ..palette.bg_raised
                },
                _ => Color::TRANSPARENT,
            };

            let row_item = container(
                row![chk, name_col, codec_cell, fetch_cell, size_cell, status_box]
                    .spacing(12)
                    .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([10, 16])
            .style(panel_style(row_bg, None, 0.0));

            rows_col = rows_col.push(row_item);
        }

        if visible_count == 0 {
            rows_col = rows_col.push(
                container(
                    text("没有匹配筛选条件的镜像或文件")
                        .size(13)
                        .font(FONT_REGULAR)
                        .color(palette.text_muted),
                )
                .width(Length::Fill)
                .padding([36, 16])
                .center_x(Length::Fill),
            );
        }

        table_card_col = table_card_col.push(
            scrollable(rows_col)
                .height(Length::Fill)
                .style(clean_scrollable_style(palette)),
        );

        let table_card = container(table_card_col)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(panel_style(palette.bg_card, Some(palette.hairline), 12.0));

        column![summary_strip, table_card]
            .spacing(10)
            .height(Length::Fill)
            .into()
    } else {
        // Calm architectural empty state (matching task_list.rs)
        let keycap_hint = |key: &'static str, desc: &'static str| {
            row![
                container(
                    text(key)
                        .size(12)
                        .font(FONT_MONO)
                        .wrapping(text::Wrapping::None)
                        .color(palette.text_secondary),
                )
                .padding([3, 8])
                .style(panel_style(palette.bg_card, Some(palette.hairline), 6.0)),
                text(desc)
                    .size(13)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None)
                    .color(palette.text_muted),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
        };

        container(
            column![
                icon(IconKind::Firmware, 36.0, palette.text_muted),
                space::vertical().height(6),
                text("粘贴 ROM / OTA 直链或选择本地镜像")
                    .size(17)
                    .font(FONT_MEDIUM)
                    .color(palette.text_primary),
                text("支持 A/B OTA（payload.bin）与线刷/工厂 ROM（.zip），仅拉取选中的镜像文件")
                    .size(13)
                    .font(FONT_REGULAR)
                    .color(palette.text_secondary),
                space::vertical().height(12),
                button(
                    container(
                        row![
                            icon(IconKind::Folder, 14.0, palette.text_primary),
                            text("选择本地 .zip / payload.bin")
                                .size(13)
                                .font(FONT_MEDIUM)
                                .wrapping(text::Wrapping::None),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .height(Length::Fill)
                    .align_y(Alignment::Center),
                )
                .height(Length::Fixed(36.0))
                .padding([0, 16])
                .style(outline_btn_style(palette))
                .on_press_maybe((!busy).then_some(Message::PayloadPickLocalFile)),
                space::vertical().height(16),
                row![
                    keycap_hint("拖入窗口", "直接解析本地 ROM / payload.bin"),
                    keycap_hint("新建下载", "遇到 .zip 直链可按需单提镜像"),
                ]
                .spacing(20)
                .align_y(Alignment::Center),
            ]
            .spacing(6)
            .align_x(Alignment::Center),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding([24, 24])
        .style(panel_style(palette.bg_main, None, 0.0))
        .into()
    };

    container(
        column![header, source_card, body]
            .spacing(16)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .padding([24, 28])
    .style(panel_style(palette.bg_main, None, 0.0))
    .into()
}
