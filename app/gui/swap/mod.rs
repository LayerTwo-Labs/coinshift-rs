use coinshift::types::ParentChainType;
use eframe::egui;
use strum::{EnumIter, IntoEnumIterator};

use crate::app::App;

mod create;
mod detail;
mod list;

use create::CreateSwap;
use detail::SwapDetail;
use list::SwapList;

#[derive(Default, EnumIter, Eq, PartialEq, strum::Display)]
enum Tab {
    #[default]
    #[strum(to_string = "Create Swap")]
    Create,
    #[strum(to_string = "Swap List")]
    List,
    #[strum(to_string = "Swap Detail")]
    Detail,
}

pub struct Swap {
    create: CreateSwap,
    list: SwapList,
    detail: SwapDetail,
    tab: Tab,
}

impl Swap {
    pub fn new(app: Option<&App>, parent_chain: ParentChainType) -> Self {
        Self {
            create: CreateSwap::new(parent_chain),
            list: SwapList::new(app),
            detail: SwapDetail::default(),
            tab: Tab::default(),
        }
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        egui::Panel::top("swap_tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                Tab::iter().for_each(|tab_variant| {
                    let tab_name = tab_variant.to_string();
                    ui.selectable_value(&mut self.tab, tab_variant, tab_name);
                })
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Create => {
                self.create.show(app, ui);
            }
            Tab::List => {
                if let Some(swap) = self.list.show(app, ui) {
                    self.detail.set_swap(swap);
                    self.tab = Tab::Detail;
                }
            }
            Tab::Detail => {
                self.detail.show(app, ui, &mut self.list);
            }
        });
    }
}
