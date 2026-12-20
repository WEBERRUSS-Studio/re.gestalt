//! GTK widgets for the Variant Tournament panel.
//!
//! This module owns widgets and input collection only. Tournament state and
//! AI round routing stay in `editor_win`; the pure state transitions stay in
//! `tournament`. In particular, rendering a variant never edits a document.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::prelude::*;

use crate::i18n;
use crate::tournament::{Criterion, Scores, Tournament, Weights};

type ChangeCallback = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
type ContinueCallback = Rc<RefCell<Option<Rc<dyn Fn(String)>>>>;

pub struct TournamentUi {
    pub panel: gtk::Box,
    pub generate: gtk::Button,
    pub compare: gtk::Button,
    pub recombine: gtk::Button,
    source: gtk::Label,
    status: gtk::Label,
    weights: [gtk::SpinButton; 4],
    list: gtk::Box,
    score_inputs: Rc<RefCell<BTreeMap<String, [gtk::SpinButton; 4]>>>,
    continuation_buttons: Rc<RefCell<Vec<gtk::Button>>>,
    updating: Rc<Cell<bool>>,
    on_change: ChangeCallback,
    on_continue: ContinueCallback,
}

impl TournamentUi {
    pub fn new() -> Self {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
        panel.set_margin_start(12);
        panel.set_margin_end(12);
        panel.set_margin_bottom(8);

        let title = gtk::Label::new(None);
        i18n::label(&title, "Variant tournament");
        title.set_xalign(0.0);
        title.add_css_class("heading");
        panel.append(&title);

        let source = gtk::Label::new(None);
        source.set_xalign(0.0);
        source.set_wrap(true);
        source.add_css_class("dim-label");
        panel.append(&source);

        let weights: [gtk::SpinButton; 4] = std::array::from_fn(|index| {
            let spin = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
            spin.set_digits(0);
            spin.set_width_chars(4);
            spin.set_value(Weights::DEFAULT.as_array()[index] as f64);
            spin
        });
        let weight_grid = gtk::Grid::new();
        weight_grid.set_row_spacing(4);
        weight_grid.set_column_spacing(8);
        for (index, criterion) in Criterion::ALL.into_iter().enumerate() {
            let label = gtk::Label::new(None);
            i18n::label(&label, criterion.label());
            label.set_xalign(0.0);
            label.set_hexpand(true);
            weight_grid.attach(&label, 0, index as i32, 1, 1);
            weight_grid.attach(&weights[index], 1, index as i32, 1, 1);
        }
        panel.append(&weight_grid);

        let generate = gtk::Button::new();
        i18n::button(&generate, "Generate variants");
        generate.add_css_class("suggested-action");
        panel.append(&generate);

        let compare = gtk::Button::new();
        i18n::button(&compare, "Compare & rank");
        panel.append(&compare);

        let recombine = gtk::Button::new();
        i18n::button(&recombine, "Recombine best two");
        panel.append(&recombine);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_min_content_height(60);
        scroller.set_max_content_height(360);
        scroller.set_propagate_natural_height(true);
        scroller.set_child(Some(&list));
        panel.append(&scroller);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.add_css_class("dim-label");
        status.set_visible(false);
        panel.append(&status);

        let ui = Self {
            panel,
            generate,
            compare,
            recombine,
            source,
            status,
            weights,
            list,
            score_inputs: Rc::new(RefCell::new(BTreeMap::new())),
            continuation_buttons: Rc::new(RefCell::new(Vec::new())),
            updating: Rc::new(Cell::new(false)),
            on_change: Rc::new(RefCell::new(None)),
            on_continue: Rc::new(RefCell::new(None)),
        };
        ui.refresh_controls(None, false);
        ui.panel.set_visible(false);
        ui
    }

    /// Callbacks are installed after the editor state exists. Score/weight
    /// edits invalidate an old comparison; they never silently choose a winner.
    pub fn set_handlers(&self, on_change: Rc<dyn Fn()>, on_continue: Rc<dyn Fn(String)>) {
        *self.on_change.borrow_mut() = Some(on_change);
        *self.on_continue.borrow_mut() = Some(on_continue);
        for spin in &self.weights {
            self.connect_spin(spin);
        }
    }

    fn connect_spin(&self, spin: &gtk::SpinButton) {
        let updating = self.updating.clone();
        let callback = self.on_change.clone();
        spin.connect_value_changed(move |_| {
            if updating.get() {
                return;
            }
            if let Some(callback) = callback.borrow().as_ref() {
                callback();
            }
        });
    }

    pub fn set_source(&self, scope: &str, characters: usize) {
        i18n::label_fmt(
            &self.source,
            "Source: {scope} · {count} characters",
            vec![
                ("scope".to_string(), scope.to_string()),
                ("count".to_string(), characters.to_string()),
            ],
        );
        self.source.set_visible(true);
    }

    pub fn weights(&self) -> Result<Weights, String> {
        Weights::new(std::array::from_fn(|index| {
            self.weights[index].value() as u32
        }))
    }

    pub fn read_scores(&self, tournament: &Tournament) -> Result<BTreeMap<String, Scores>, String> {
        let inputs = self.score_inputs.borrow();
        let mut result = BTreeMap::new();
        for variant in tournament.current_round() {
            let spins = inputs
                .get(&variant.id)
                .ok_or_else(|| crate::tournament::INVALID_SCORES.to_string())?;
            let values: [u8; 4] = std::array::from_fn(|index| spins[index].value() as u8);
            result.insert(variant.id.clone(), Scores::new(values)?);
        }
        Ok(result)
    }

    /// Rebuild the current round's cards. Existing variants are never removed
    /// from the model; only the visible current-round inputs are repainted.
    pub fn render(&self, tournament: &Tournament, scores: &BTreeMap<String, Scores>) {
        self.updating.set(true);
        clear_box(&self.list);
        self.score_inputs.borrow_mut().clear();
        self.continuation_buttons.borrow_mut().clear();

        for variant in tournament.current_round() {
            let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
            card.set_margin_top(6);
            card.set_margin_bottom(6);

            let name =
                gtk::Label::new(Some(&format!("{} · Round {}", variant.name, variant.round)));
            name.set_xalign(0.0);
            name.set_wrap(true);
            name.add_css_class("heading");
            card.append(&name);

            let effect = gtk::Label::new(Some(&format!(
                "Intended effect: {}",
                variant.intended_effect
            )));
            effect.set_xalign(0.0);
            effect.set_wrap(true);
            effect.add_css_class("dim-label");
            card.append(&effect);

            let text = gtk::Label::new(Some(&variant.text));
            text.set_xalign(0.0);
            text.set_wrap(true);
            text.set_selectable(true);
            card.append(&text);

            let score_grid = gtk::Grid::new();
            score_grid.set_row_spacing(3);
            score_grid.set_column_spacing(6);
            let spins: [gtk::SpinButton; 4] = std::array::from_fn(|index| {
                let criterion = Criterion::ALL[index];
                let spin = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
                spin.set_digits(0);
                spin.set_width_chars(4);
                spin.set_value(
                    scores
                        .get(&variant.id)
                        .copied()
                        .unwrap_or_default()
                        .get(criterion) as f64,
                );
                self.connect_spin(&spin);
                let label = gtk::Label::new(None);
                i18n::label(&label, criterion.label());
                label.set_xalign(0.0);
                label.set_hexpand(true);
                score_grid.attach(&label, 0, index as i32, 1, 1);
                score_grid.attach(&spin, 1, index as i32, 1, 1);
                spin
            });
            self.score_inputs
                .borrow_mut()
                .insert(variant.id.clone(), spins);
            card.append(&score_grid);

            if let Some(score) = tournament.ranked_score(&variant.id) {
                let weighted = gtk::Label::new(None);
                i18n::label_fmt(
                    &weighted,
                    "Weighted score: {score}",
                    vec![("score".to_string(), format!("{:.2}", score as f64 / 100.0))],
                );
                weighted.set_xalign(0.0);
                weighted.add_css_class("dim-label");
                card.append(&weighted);
            }

            if tournament.can_choose() {
                let choose = gtk::Button::new();
                i18n::button(&choose, "Continue with this variant");
                choose.add_css_class("suggested-action");
                let callback = self.on_continue.borrow().clone();
                let id = variant.id.clone();
                choose.connect_clicked(move |_| {
                    if let Some(callback) = callback.as_ref() {
                        callback(id.clone());
                    }
                });
                self.continuation_buttons.borrow_mut().push(choose.clone());
                card.append(&choose);
            }
            self.list.append(&card);
        }
        self.updating.set(false);
    }

    pub fn clear(&self) {
        self.updating.set(true);
        clear_box(&self.list);
        self.score_inputs.borrow_mut().clear();
        self.continuation_buttons.borrow_mut().clear();
        self.source.set_text("");
        self.source.set_visible(false);
        self.status.set_visible(false);
        self.updating.set(false);
        self.refresh_controls(None, false);
    }

    pub fn refresh_controls(&self, tournament: Option<&Tournament>, busy: bool) {
        self.generate.set_sensitive(!busy && tournament.is_none());
        self.compare
            .set_sensitive(!busy && tournament.is_some_and(|tournament| tournament.can_compare()));
        self.recombine.set_sensitive(
            !busy && tournament.is_some_and(|tournament| tournament.can_recombine()),
        );
        let can_choose = !busy && tournament.is_some_and(|tournament| tournament.can_choose());
        for button in self.continuation_buttons.borrow().iter() {
            button.set_sensitive(can_choose);
        }
    }

    pub fn set_continuation_enabled(&self, enabled: bool) {
        for button in self.continuation_buttons.borrow().iter() {
            button.set_sensitive(enabled);
        }
    }

    pub fn set_status(&self, msgid: &str, error: bool) {
        i18n::label(&self.status, msgid);
        self.status.set_visible(!msgid.is_empty());
        self.status.remove_css_class("error");
        if error {
            self.status.add_css_class("error");
        }
    }

    pub fn set_error(&self, error: &str) {
        self.status.set_text(error);
        self.status.set_visible(true);
        self.status.add_css_class("error");
    }
}

impl Default for TournamentUi {
    fn default() -> Self {
        Self::new()
    }
}

fn clear_box(box_: &gtk::Box) {
    while let Some(child) = box_.first_child() {
        box_.remove(&child);
    }
}
