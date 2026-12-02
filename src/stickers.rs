use crate::{emoji, SharedCtx};
use crate::{
    locale::tr,
    skin::{menu_action, Skin},
};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    v_flex, Disableable, Selectable,
};
use gpui_component::{
    menu::{ContextMenuExt, PopupMenu},
    tooltip::Tooltip,
    Sizable,
};
use std::future::Future;
use tokio::runtime::Handle;
pub struct Stickers {
    ctx: SharedCtx,
    key: String,
    rt: Handle,
    items: Vec<emoji::EmojiEntry>,
    name: Entity<InputState>,
    renaming: Option<String>,
    pack: Option<(
        std::path::PathBuf,
        emoji::PackInspect,
        std::collections::HashSet<String>,
    )>,
    status: String,
}
impl Stickers {
    pub fn panel(
        ctx: SharedCtx,
        key: String,
        rt: Handle,
        w: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>, String> {
        let items = emoji::load_emojis(&ctx.st.data_dir)?;
        Ok(cx.new(|cx| Self {
            ctx,
            key,
            rt,
            items,
            pack: None,
            renaming: None,
            name: cx.new(|cx| InputState::new(w, cx).placeholder(tr("表情新名称"))),
            status: String::new(),
        }))
    }
    fn menu(
        &self,
        view: WeakEntity<Self>,
        mut menu: PopupMenu,
        entry: Option<&emoji::EmojiEntry>,
    ) -> PopupMenu {
        if let Some(entry) = entry {
            let id = entry.id.clone();
            let name = entry.name.clone();
            menu = menu.item(menu_action("改名", view.clone(), move |s, w, cx| {
                s.renaming = Some(id.clone());
                s.name.update(cx, |i, cx| i.set_value(name.clone(), w, cx));
                cx.focus_view(&s.name, w);
                cx.notify();
            }));
            let id = entry.id.clone();
            menu = menu.item(menu_action(
                "移到首位",
                view.clone(),
                move |s, _, cx| s.reorder(vec![id.clone()], cx),
            ));
            let id = entry.id.clone();
            menu = menu
                .item(menu_action("删除", view.clone(), move |s, _, cx| {
                    let st = s.ctx.st.clone();
                    let id = id.clone();
                    s.job(
                        async move {
                            if rfd::AsyncMessageDialog::new()
                                .set_description(tr("删除这个表情？"))
                                .set_buttons(rfd::MessageButtons::YesNo)
                                .show()
                                .await
                                == rfd::MessageDialogResult::Yes
                            {
                                emoji::delete_emoji(vec![id], &st).await?;
                            }
                            Ok(String::new())
                        },
                        cx,
                    );
                }))
                .separator();
        }
        for (i, label) in ["导入图片或视频", "导入表情包", "导出表情包"]
            .into_iter()
            .enumerate()
        {
            menu = menu.item(
                menu_action(label, view.clone(), move |s, _, cx| s.files(i as u8, cx))
                    .disabled(i == 2 && self.items.is_empty()),
            );
        }
        menu
    }
    fn reorder(&self, ids: Vec<String>, cx: &mut Context<Self>) {
        let st = self.ctx.st.clone();
        self.job(
            async move {
                emoji::reorder_emojis(ids, &st).await?;
                Ok(String::new())
            },
            cx,
        )
    }
    fn job(
        &self,
        f: impl Future<Output = Result<String, String>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let task = self.rt.spawn(f);
        cx.spawn(async move |weak, cx| {
            let result = task.await.map_err(|e| e.to_string()).and_then(|r| r);
            let _ = weak.update(cx, |s, cx| {
                s.status = result.unwrap_or_else(|e| e);
                match emoji::load_emojis(&s.ctx.st.data_dir) {
                    Ok(items) => s.items = items,
                    Err(e) => s.status = e,
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn files(&self, mode: u8, cx: &mut Context<Self>) {
        let st = self.ctx.st.clone();
        if mode == 1 {
            let rt = self.rt.clone();
            cx.spawn(async move |weak, cx| {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .add_filter(tr("表情包"), &["ipmojis"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                let path = file.path().to_owned();
                let p = path.clone();
                let result = rt
                    .spawn_blocking(move || emoji::inspect_pack(&st.data_dir, &p))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r);
                weak.update(cx, |s, cx| {
                    match result {
                        Ok(info) => {
                            let picked = info
                                .items
                                .iter()
                                .filter(|it| !it.duplicate && it.problem.is_none())
                                .map(|it| it.file.clone())
                                .collect();
                            s.pack = Some((path, info, picked));
                        }
                        Err(e) => s.status = e,
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }
        self.job(
            async move {
                let d = rfd::AsyncFileDialog::new();
                match mode {
                    0 => {
                        let Some(files) = d.pick_files().await else {
                            return Ok(String::new());
                        };
                        let r = emoji::import_emoji(
                            files
                                .into_iter()
                                .map(|f| f.path().to_string_lossy().into_owned())
                                .collect(),
                            &st,
                        )
                        .await?;
                        Ok(format!(
                            "{} {} · {} {}",
                            tr("已导入"),
                            r["imported"].as_array().map_or(0, Vec::len),
                            tr("跳过"),
                            r["skipped"].as_array().map_or(0, Vec::len)
                        ))
                    }
                    _ => {
                        let Some(file) = d.set_file_name("表情包.ipmojis").save_file().await
                        else {
                            return Ok(String::new());
                        };
                        let n = emoji::export_pack(&st.data_dir, &[], file.path(), "表情包")?;
                        Ok(format!("{} {n}", tr("已导出")))
                    }
                }
            },
            cx,
        )
    }
}
impl Render for Stickers {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sk = Skin::get(cx);
        let mut page = v_flex().id("stickers").min_h_0().flex_1().gap(px(4.));
        if let Some((_, info, picked)) = &self.pack {
            let mut pick = v_flex()
                .id("inspect-pack")
                .size_full()
                .overflow_y_scroll()
                .p_3()
                .gap_1()
                .child(info.name.clone());
            for (i, it) in info.items.iter().enumerate() {
                let file = it.file.clone();
                pick = pick.child(
                    Button::new(("pack-item", i))
                        .label(it.name.clone())
                        .selected(picked.contains(&file))
                        .disabled(it.duplicate || it.problem.is_some())
                        .on_click(cx.listener(move |s, _, _, cx| {
                            if let Some((_, _, sel)) = &mut s.pack {
                                if !sel.remove(&file) {
                                    sel.insert(file.clone());
                                }
                            }
                            cx.notify();
                        })),
                );
            }
            return pick.child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("import-picked")
                            .primary()
                            .label(format!("{} ({})", tr("确认"), picked.len()))
                            .disabled(picked.is_empty())
                            .on_click(cx.listener(|s, _, _, cx| {
                                let Some((path, _, sel)) = s.pack.take() else {
                                    return;
                                };
                                if sel.is_empty() {
                                    return;
                                }
                                let st = s.ctx.st.clone();
                                s.job(
                                    async move {
                                        let (n, skipped) = emoji::import_pack(
                                            &st.data_dir,
                                            &path,
                                            &sel.into_iter().collect::<Vec<_>>(),
                                        )?;
                                        Ok(format!(
                                            "{} {n} · {} {}",
                                            tr("已导入"),
                                            tr("跳过"),
                                            skipped.len()
                                        ))
                                    },
                                    cx,
                                );
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("cancel-pack")
                            .label(tr("取消"))
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.pack = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        let view = cx.weak_entity();
        let mut grid = v_flex()
            .id("sticker-grid")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap(px(6.));
        if self.items.is_empty() {
            grid = grid
                .items_center()
                .px(px(8.)).pt(px(16.)).gap(px(4.)).text_center().text_size(px(13.)).text_color(sk.text)
                .child(tr("还没有自定义表情"))
                .child(
                    div()
                        .text_size(px(12.)).line_height(px(17.)).text_color(sk.sub)
                        .child(tr("右键可导入图片（含 WebP）、WebM 或表情包，单个表情不超过 16MB；也可在聊天中右键图片/WebM，选「添加到表情」")),
                );
        }
        for (row, items) in self.items.chunks(5).enumerate() {
            let mut r = h_flex().flex_none().justify_between();
            for (j, entry) in items.iter().enumerate() {
                let ix = row * 5 + j;
                let path = emoji::emoji_dir(&self.ctx.st.data_dir).join(&entry.file);
                let hover = path.clone();
                let id = entry.id.clone();
                let e = entry.clone();
                let v = view.clone();
                let cell = div()
                    .id(("sticker", ix))
                    .size(px(71.))
                    .rounded(px(6.))
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(move |d| d.bg(sk.hover))
                    .child(
                        crate::media::thumbnail(path.clone())
                            .id(("sticker-img", ix))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .tooltip(move |w, cx| {
                        let p = hover.clone();
                        Tooltip::element(move |_, _| {
                            crate::media::thumbnail(p.clone())
                                .id("preview")
                                .size(px(188.))
                                .object_fit(ObjectFit::Contain)
                        })
                        .build(w, cx)
                    })
                    .on_drag(StickerDrag(id.clone(), path), |d, _, _, cx| {
                        cx.new(|_| d.clone())
                    })
                    .on_drop(cx.listener(move |s, drag: &StickerDrag, _, cx| {
                        let mut ids: Vec<_> = s.items.iter().map(|e| e.id.clone()).collect();
                        if let Some(from) = ids.iter().position(|id| id == &drag.0) {
                            let id = ids.remove(from);
                            ids.insert(ix.min(ids.len()), id);
                            s.reorder(ids, cx);
                        }
                    }))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        let n = s.ctx.clone();
                        let key = s.key.clone();
                        let id = id.clone();
                        s.job(
                            async move {
                                emoji::send_one(&n, &key, &id, "").await?;
                                Ok(String::new())
                            },
                            cx,
                        );
                    }))
                    .context_menu(move |menu, _, cx| {
                        v.read_with(cx, |s, _| s.menu(v.clone(), menu, Some(&e)))
                            .unwrap()
                    });
                r = r.child(div().id(("sticker-cell", ix)).child(cell));
            }
            grid = grid.child(r);
        }
        let v = view.clone();
        page = page.child(
            div()
                .id("library")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(grid)
                .context_menu(move |menu, _, cx| {
                    v.read_with(cx, |s, _| s.menu(v.clone(), menu, None))
                        .unwrap()
                }),
        );
        if self.renaming.is_some() {
            page =
                page.child(
                    h_flex()
                        .gap_1()
                        .child(Input::new(&self.name).small())
                        .child(Button::new("rename").small().label(tr("保存")).on_click(
                            cx.listener(|s, _, _, cx| {
                                let name = s.name.read(cx).value().to_string();
                                if name.trim().is_empty() {
                                    s.status = tr("请输入新名称").into();
                                    cx.notify();
                                    return;
                                }
                                let Some(id) = s.renaming.take() else { return };
                                let st = s.ctx.st.clone();
                                s.job(
                                    async move {
                                        emoji::rename_emoji(id, name, &st).await?;
                                        Ok(String::new())
                                    },
                                    cx,
                                );
                                cx.notify();
                            }),
                        )),
                );
        }
        if !self.status.is_empty() {
            page = page.child(
                div()
                    .text_size(px(11.))
                    .text_color(sk.sub)
                    .child(self.status.clone()),
            );
        }
        page
    }
}
#[derive(Clone)]
struct StickerDrag(String, std::path::PathBuf);
impl Render for StickerDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        crate::media::thumbnail(self.1.clone())
            .size(px(60.))
            .object_fit(ObjectFit::Contain)
    }
}
