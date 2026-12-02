//! Traces: the span table, its filters, and the detail row.
//!
//! The local endpoint carries no prompt or completion text, so the detail row
//! shows what the payload actually has: identifiers, tokens, timing and a
//! latency bar. Nothing here invents content the proxy never sent.

use std::time::Duration;

use gpui_kit::base::input::{InputEvent, InputState};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::domain::format;
use crate::domain::traces::{self, Filter, SortColumn};
use crate::domain::usage::SpanRecord;
use crate::ui::store::DashboardStore;
use crate::ui::virtual_rows::RowsList;
use crate::ui::widgets;
use crate::ui::widgets::span_detail::{latency_color, span_detail, status_badge, status_label};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

struct RowsCache {
    snapshot: usize,
    filter: Filter,
    sort: SortColumn,
    descending: bool,
    rows: std::sync::Arc<Vec<SpanRecord>>,
}

pub struct TracesPage {
    store: Entity<DashboardStore>,
    search: Entity<InputState>,
    search_debounce: Option<Task<()>>,
    filter: Filter,
    sort: SortColumn,
    descending: bool,
    expanded: Option<String>,
    /// Filtering and sorting for one snapshot and one filter, reused across
    /// frames. Recomputing them per scroll frame copies the whole span page.
    rows_cache: Option<RowsCache>,
    /// The table's scroll state. Rows keep a fixed height while collapsed and
    /// grow while expanded, so the list is told which row changed instead of
    /// falling back to a container that repaints the whole page.
    rows_list: RowsList,
    focus: FocusHandle,
}

impl TracesPage {
    pub fn new(store: Entity<DashboardStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search by model, provider, trace ID…")
        });

        cx.subscribe_in(
            &search,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let query = this.search.read(cx).value().to_string();
                    if query.is_empty() || query == this.filter.query {
                        this.set_query(query, cx);
                    } else {
                        this.search_debounce = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
                            let _ = this.update(cx, |this, cx| this.set_query(query, cx));
                        }));
                    }
                }
                InputEvent::PressEnter { .. } => {
                    let query = this.search.read(cx).value().to_string();
                    this.set_query(query, cx);
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        )
        .detach();

        Self {
            store,
            search,
            search_debounce: None,
            filter: Filter::default(),
            sort: SortColumn::Time,
            descending: true,
            expanded: None,
            rows_cache: None,
            rows_list: RowsList::new(px(36.)),
            focus: cx.focus_handle(),
        }
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_debounce = None;
        if self.filter.query == query {
            return;
        }
        self.filter.query = query;
        cx.notify();
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn expanded(&self) -> Option<&str> {
        self.expanded.as_deref()
    }

    pub fn sort(&self) -> (SortColumn, bool) {
        (self.sort, self.descending)
    }

    fn cached_rows(&mut self, cx: &App) -> std::sync::Arc<Vec<SpanRecord>> {
        let Some(snapshot) = self.store.read(cx).dashboard().snapshot() else {
            return std::sync::Arc::new(Vec::new());
        };
        let key = std::sync::Arc::as_ptr(&snapshot.data) as usize;

        if let Some(cache) = &self.rows_cache
            && cache.snapshot == key
            && cache.filter == self.filter
            && cache.sort == self.sort
            && cache.descending == self.descending
        {
            return cache.rows.clone();
        }

        let rows = std::sync::Arc::new(traces::apply(
            &snapshot.data.spans,
            &self.filter,
            self.sort,
            self.descending,
        ));
        self.rows_cache = Some(RowsCache {
            snapshot: key,
            filter: self.filter.clone(),
            sort: self.sort,
            descending: self.descending,
            rows: rows.clone(),
        });
        rows
    }

    pub fn visible_rows(&self, cx: &App) -> Vec<SpanRecord> {
        let spans = self
            .store
            .read(cx)
            .dashboard()
            .snapshot()
            .map(|snapshot| snapshot.data.spans.clone())
            .unwrap_or_default();
        traces::apply(&spans, &self.filter, self.sort, self.descending)
    }

    /// Opens or closes a row. Public so a test can drive the same transition the
    /// click handler drives.
    pub fn toggle_row(&mut self, span_id: &str, cx: &mut Context<Self>) {
        self.expanded = if self.expanded.as_deref() == Some(span_id) {
            None
        } else {
            Some(span_id.to_owned())
        };
        cx.notify();
    }

    pub fn set_sort(&mut self, column: SortColumn, cx: &mut Context<Self>) {
        if self.sort == column {
            self.descending = !self.descending;
        } else {
            self.sort = column;
            // Text sorts read best A→Z; numbers read best biggest-first.
            self.descending = !matches!(column, SortColumn::Model);
        }
        cx.notify();
    }
}

impl Render for TracesPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.cached_rows(cx);
        let data = self
            .store
            .read(cx)
            .dashboard()
            .snapshot()
            .map(|snapshot| snapshot.data.clone());
        let all_spans: &[SpanRecord] = data.as_ref().map_or(&[], |data| data.spans.as_slice());
        let dashboard = self.store.read(cx).dashboard().clone();

        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(widgets::page_header(
                "Traces",
                Some(format!("{} of {} spans", rows.len(), all_spans.len())),
                None,
                self.controls(all_spans, cx),
                cx,
            ))
            .child(if dashboard.is_initial_load() {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .child(Spinner::new().large())
                    .into_any_element()
            } else if let Some(error) = dashboard.error()
                && all_spans.is_empty()
            {
                widgets::failure_state(error, cx)
            } else if rows.is_empty() {
                widgets::empty_state(
                    if self.filter.is_narrowed() {
                        "No spans match your filters"
                    } else {
                        "No traces yet"
                    },
                    "Traces appear once LLM calls flow through the proxy.",
                    cx,
                )
            } else {
                // Every row goes through `list`, expanded or not: a taller row is
                // re-measured instead of dropping the table back to a container
                // that lays out all 200 rows on every scroll frame.
                self.rows_list
                    .sync(rows.len(), self.expanded.as_deref(), |id| {
                        rows.iter().position(|span| span.span_id == id)
                    });
                let list_rows = rows.clone();
                let entity = cx.entity();
                v_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .child(self.header_row(cx))
                    .child(
                        div().flex_1().min_h_0().child(
                            list(self.rows_list.state(), move |index, _window, cx| {
                                entity.update(cx, |this, cx| this.row(&list_rows[index], cx))
                            })
                            .h_full(),
                        ),
                    )
                    .into_any_element()
            })
    }
}

impl TracesPage {
    fn controls(&self, spans: &[SpanRecord], cx: &mut Context<Self>) -> AnyElement {
        let models = traces::models(spans);
        let statuses = traces::statuses(spans);
        let selected_model = self.filter.model.clone();
        let selected_status = self.filter.status;

        let entity = cx.entity();

        let model_menu = {
            let entity = entity.clone();
            let models = models.clone();
            let current = selected_model.clone();
            move |menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>| {
                let all = entity.clone();
                let menu = menu.item(PopupMenuItem::new("All models").on_click(
                    move |_, _, cx: &mut App| {
                        all.update(cx, |this, cx| {
                            this.filter.model = None;
                            cx.notify();
                        });
                    },
                ));

                models.iter().fold(menu, |menu, model| {
                    let model = model.clone();
                    let entity = entity.clone();
                    let is_current = current.as_deref() == Some(model.as_str());

                    menu.item(
                        PopupMenuItem::new(model.clone())
                            .checked(is_current)
                            .on_click(move |_, _, cx: &mut App| {
                                let model = model.clone();
                                entity.update(cx, |this, cx| {
                                    this.filter.model = Some(model);
                                    cx.notify();
                                });
                            }),
                    )
                })
            }
        };

        let status_menu = {
            let entity = entity.clone();
            let statuses = statuses.clone();
            move |menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>| {
                let all = entity.clone();
                let menu = menu.item(PopupMenuItem::new("Any status").on_click(
                    move |_, _, cx: &mut App| {
                        all.update(cx, |this, cx| {
                            this.filter.status = None;
                            cx.notify();
                        });
                    },
                ));

                statuses.iter().fold(menu, |menu, status| {
                    let status = *status;
                    let entity = entity.clone();
                    let is_current = selected_status == Some(status);

                    menu.item(
                        PopupMenuItem::new(status_label(status))
                            .checked(is_current)
                            .on_click(move |_, _, cx: &mut App| {
                                entity.update(cx, |this, cx| {
                                    this.filter.status = Some(status);
                                    cx.notify();
                                });
                            }),
                    )
                })
            }
        };

        let mut row = h_flex().items_center().gap_2();

        row = row.child(
            div()
                .w(px(280.))
                .flex_shrink_0()
                .child(Input::new(&self.search).small().cleanable(true)),
        );

        row = row
            .child(
                gpui_kit::component::button::DropdownButton::new("trace-model-filter")
                    .button(
                        Button::new("trace-model-trigger")
                            .small()
                            .outline()
                            .label(selected_model.unwrap_or_else(|| "All models".to_owned())),
                    )
                    .dropdown_menu(model_menu),
            )
            .child(
                gpui_kit::component::button::DropdownButton::new("trace-status-filter")
                    .button(
                        Button::new("trace-status-trigger").small().outline().label(
                            selected_status
                                .map(status_label)
                                .unwrap_or_else(|| "Any status".to_owned()),
                        ),
                    )
                    .dropdown_menu(status_menu),
            )
            .child({
                let store = self.store.clone();
                let loading = self.store.read(cx).dashboard().is_fetching();
                Button::new("trace-refresh")
                    .label(if loading { "Refreshing…" } else { "Refresh" })
                    .small()
                    .outline()
                    .on_click(move |_, _, cx| {
                        store.update(cx, |store, cx| store.refresh(cx));
                    })
            });

        row.into_any_element()
    }

    fn header_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let header = |label: &'static str, flex: f32, column: Option<SortColumn>| {
            let mut cell = h_flex()
                .flex_grow(flex)
                .flex_basis(px(0.))
                .items_center()
                .gap_1();

            if let Some(column) = column {
                let active = self.sort == column;
                let arrow = if !active {
                    ""
                } else if self.descending {
                    " ↓"
                } else {
                    " ↑"
                };

                cell = cell.child(
                    div()
                        .id(("sort", column as usize))
                        .text_xs()
                        .text_color(if active {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.set_sort(column, cx)))
                        .child(format!("{label}{arrow}")),
                );
            } else {
                cell = cell.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                );
            }

            cell.into_any_element()
        };

        h_flex()
            .w_full()
            .items_center()
            .gap_3()
            .px_6()
            .h(px(36.))
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(theme_band(cx))
            .child(header("Time", 2.0, Some(SortColumn::Time)))
            .child(header("Model", 3.0, Some(SortColumn::Model)))
            .child(header("Provider", 2.0, None))
            .child(header("Status", 1.0, None))
            .child(header("Tokens", 2.0, Some(SortColumn::Tokens)))
            .child(header("Cost", 1.0, Some(SortColumn::Cost)))
            .child(header("Latency", 1.0, Some(SortColumn::Latency)))
            .child(div().w(px(16.)).flex_shrink_0())
    }

    fn row(&self, span: &SpanRecord, cx: &mut Context<Self>) -> AnyElement {
        let expanded = self.expanded.as_deref() == Some(span.span_id.as_str());
        let id = span.span_id.clone();
        let row_cx = cx.entity();

        let summary_row = h_flex()
            .id(ElementId::Name(format!("span-{}", span.span_id).into()))
            .w_full()
            .items_center()
            .gap_3()
            .px_6()
            .h(px(36.))
            .border_b_1()
            .border_color(cx.theme().border)
            .when(expanded, |this| this.bg(cx.theme().list_active))
            .hover(|this| this.bg(cx.theme().table_hover))
            .cursor_pointer()
            .on_click({
                let entity = row_cx.clone();
                let id = id.clone();
                move |_, _, cx| {
                    entity.update(cx, |this, cx| this.toggle_row(&id, cx));
                }
            })
            .child(
                div()
                    .flex_grow(2.0)
                    .flex_basis(px(0.))
                    .text_xs()
                    .font_family("monospace")
                    .child(format::clock_time(span.timestamp)),
            )
            .child(
                div()
                    .flex_grow(3.0)
                    .flex_basis(px(0.))
                    .text_sm()
                    .text_ellipsis()
                    .child(span.model.clone()),
            )
            .child(
                div()
                    .flex_grow(2.0)
                    .flex_basis(px(0.))
                    .text_xs()
                    .text_ellipsis()
                    .text_color(cx.theme().muted_foreground)
                    .child(span.provider.clone()),
            )
            .child(
                div()
                    .flex_grow(1.0)
                    .flex_basis(px(0.))
                    .child(status_badge(span.status, cx)),
            )
            .child(
                div()
                    .flex_grow(2.0)
                    .flex_basis(px(0.))
                    .text_xs()
                    .font_family("monospace")
                    .child(format::tokens(span.total_tokens)),
            )
            .child(
                div()
                    .flex_grow(1.0)
                    .flex_basis(px(0.))
                    .text_xs()
                    .font_family("monospace")
                    .child(format::usd(span.cost_usd)),
            )
            .child(
                div()
                    .flex_grow(1.0)
                    .flex_basis(px(0.))
                    .text_xs()
                    .font_family("monospace")
                    .text_color(latency_color(span.duration_ms, cx))
                    .child(format::latency(span.duration_ms)),
            )
            .child(
                div()
                    .w(px(16.))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if expanded { "▾" } else { "▸" }),
            );

        if !expanded {
            return summary_row.into_any_element();
        }

        v_flex()
            .w_full()
            .child(summary_row)
            .child(span_detail(span, cx))
            .into_any_element()
    }
}

fn theme_band(cx: &App) -> Hsla {
    crate::ui::theme::surface(cx)
}

#[cfg(test)]
mod tests {
    // Explicit imports: this module globs `gpui_kit::*`, so `use super::*`
    // would shadow the builtin `#[test]` attribute.
    use super::{SEARCH_DEBOUNCE, TracesPage};
    use crate::domain::dashboard::TelemetrySnapshot;
    use crate::domain::traces::{Filter, SortColumn, apply};
    use crate::domain::usage::{SpanRecord, SpanStatus};
    use crate::ui::store::DashboardStore;
    use gpui_kit::base::input::InputEvent;
    use gpui_kit::{AppContext as _, TestAppContext};

    #[test]
    fn the_filter_type_is_the_one_the_page_uses() {
        let filter = Filter {
            status: Some(SpanStatus::Error),
            ..Filter::default()
        };
        assert!(filter.is_narrowed());
        assert_eq!(apply(&[], &filter, SortColumn::Time, true).len(), 0);
    }

    #[gpui_kit::test]
    fn typing_debounces_while_clearing_and_enter_flush_immediately(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (page, cx) = cx.add_window_view(|window, cx| {
            let store = cx.new(|_| {
                DashboardStore::seeded(TelemetrySnapshot {
                    spans: vec![SpanRecord {
                        span_id: "s1".to_owned(),
                        trace_id: "t1".to_owned(),
                        model: "claude-opus-4".to_owned(),
                        provider: "anthropic".to_owned(),
                        input_tokens: 10,
                        output_tokens: 5,
                        total_tokens: 15,
                        cost_usd: 0.01,
                        duration_ms: 100.0,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                        status: SpanStatus::Ok,
                        timestamp: jiff::Timestamp::now(),
                        name: "chat".to_owned(),
                        input_content: None,
                        output_content: None,
                    }],
                    ..TelemetrySnapshot::default()
                })
            });
            TracesPage::new(store, window, cx)
        });

        let search = cx.update(|_, cx| page.read(cx).search.clone());

        cx.update(|window, cx| {
            search.update(cx, |state, cx| state.replace_all("gem", window, cx));
        });
        assert_eq!(cx.update(|_, cx| page.read(cx).filter().query.clone()), "");
        assert!(cx.update(|_, cx| page.read(cx).search_debounce.is_some()));

        cx.background_executor.advance_clock(SEARCH_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| page.read(cx).filter().query.clone()),
            "gem"
        );
        assert!(cx.update(|_, cx| page.read(cx).search_debounce.is_none()));

        // Clearing the search input applies immediately without waiting.
        cx.update(|window, cx| {
            search.update(cx, |state, cx| state.replace_all("", window, cx));
        });
        assert_eq!(cx.update(|_, cx| page.read(cx).filter().query.clone()), "");
        assert!(cx.update(|_, cx| page.read(cx).search_debounce.is_none()));

        // Pressing Enter flushes a pending debounced query immediately.
        cx.update(|window, cx| {
            search.update(cx, |state, cx| state.replace_all("opus", window, cx));
        });
        assert_eq!(cx.update(|_, cx| page.read(cx).filter().query.clone()), "");
        cx.update(|_, cx| {
            search.update(cx, |_, cx| {
                cx.emit(InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                });
            });
        });
        assert_eq!(
            cx.update(|_, cx| page.read(cx).filter().query.clone()),
            "opus"
        );
        assert!(cx.update(|_, cx| page.read(cx).search_debounce.is_none()));
    }
}
