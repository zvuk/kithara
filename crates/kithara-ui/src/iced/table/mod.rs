mod paint;
#[cfg(test)]
mod tests;
mod widget;

pub(in crate::iced) use self::paint::local_rect;
pub(crate) use self::widget::{carried, sync_table_scroll, table};
