//! A document its owner lends the realm for one call at a time.
//!
//! The owner keeps the document: the parser holds it while it parses, the engine shares it with
//! what renders it. For each call into the realm it lends it, and the realm reads and changes it
//! through the [`Lending`] it was installed with. Between calls the realm has none: a script
//! that reaches for it then throws the error of a document the host holds.

use std::any::Any;
use std::cell::{Ref, RefCell, RefMut};
use std::mem;
use std::rc::Rc;
use std::sync::Arc;

use gosub_interface::interaction::InteractionState;
use gosub_interface::script::{LayoutQuery, LentDocument};

use crate::realm::{InteractionHandle, LayoutHandle};
use crate::tree::DomTree;

/// Where the realm finds its document when it reads or changes it. `None` when it has none to
/// read, or none it may change: the member throws.
pub(crate) trait DocSource {
    fn read(&self) -> Option<Ref<'_, dyn DomTree>>;
    fn write(&self) -> Option<RefMut<'_, dyn DomTree + 'static>>;
    /// The document as its owner's type, for the owner's layout to read: `None` for one the
    /// realm owns.
    fn any(&self) -> Option<Ref<'_, dyn Any>> {
        None
    }
}

/// A document the realm has for its life, as [`crate::install`] takes it.
pub(crate) struct Owned(pub(crate) Rc<RefCell<dyn DomTree>>);

impl DocSource for Owned {
    fn read(&self) -> Option<Ref<'_, dyn DomTree>> {
        self.0.try_borrow().ok()
    }

    fn write(&self) -> Option<RefMut<'_, dyn DomTree + 'static>> {
        self.0.try_borrow_mut().ok()
    }
}

/// The owner's half of a lent document: [`Lending::lend`] puts it in the realm's hands for one
/// call. Cloning gives another handle to the same slot.
#[derive(Clone)]
pub struct Lending {
    slot: Rc<dyn Slot>,
    interaction: InteractionHandle,
    layout: LayoutHandle,
}

impl Lending {
    /// A slot for documents of type `D`. `stand_in` is any `D`: while a document is lent to be
    /// changed, its owner holds the stand-in in its place.
    pub fn new<D: DomTree + Any>(stand_in: D) -> Self {
        Self {
            slot: Rc::new(TypedSlot {
                lent: RefCell::new(Lent::Nothing),
                stand_in: RefCell::new(Some(stand_in)),
            }),
            interaction: InteractionHandle::default(),
            layout: crate::realm::no_layout(),
        }
    }

    /// Runs `run` with `document` and `interaction` in the realm's hands, and gives them back
    /// after it, also when it panics. A document of another type than the slot's is not lent.
    /// What scripts set in the realm's own state while none was lent (the parse's scripts) goes
    /// to `interaction` here, where it has nothing for the same control; the realm keeps none of
    /// it. Lending is not nested: an inner lend would take the outer state's entries so.
    pub fn lend<T>(
        &self,
        document: Option<LentDocument<'_>>,
        interaction: Option<&mut InteractionState>,
        layout: Option<&mut Box<dyn LayoutQuery>>,
        run: impl FnOnce() -> T,
    ) -> T {
        let mut back = GiveBack {
            slot: &*self.slot,
            document: None,
            interaction: None,
            state: &self.interaction,
            layout: None,
            layout_state: &self.layout,
        };
        let mut refused = false;
        if let Some(mut document) = document {
            if self.slot.put(&mut document) {
                back.document = Some(document);
            } else {
                refused = true;
            }
        }
        // the layout is of the document lent with it: not lent where that one was refused
        if let Some(layout) = layout.filter(|_| !refused) {
            mem::swap(&mut *self.layout.borrow_mut(), layout);
            back.layout = Some(layout);
        }
        if let Some(interaction) = interaction {
            mem::swap(&mut *self.interaction.borrow_mut(), interaction);
            // what scripts set while no state was lent (the parse's) is the page's: handed over
            // once, without overriding what the owner has
            let mut lent = self.interaction.borrow_mut();
            for (id, edit) in interaction.edits.drain() {
                lent.edits.entry(id).or_insert(edit);
            }
            for (id, checked) in interaction.checked.drain() {
                lent.checked.entry(id).or_insert(checked);
            }
            let focus = interaction.focus.take();
            let focus_visible = mem::take(&mut interaction.focus_visible);
            if lent.focus.is_none() {
                lent.focus = focus;
                lent.focus_visible = focus_visible;
            }
            drop(lent);
            back.interaction = Some(interaction);
        }

        run()
    }

    /// Whether a document is lent to be changed right now.
    pub fn lent_to_change(&self) -> bool {
        self.slot.write().is_some()
    }

    pub(crate) fn source(&self) -> Rc<dyn DocSource> {
        let slot: Rc<dyn Slot> = Rc::clone(&self.slot);
        slot
    }

    pub(crate) fn interaction(&self) -> InteractionHandle {
        Rc::clone(&self.interaction)
    }

    pub(crate) fn layout(&self) -> LayoutHandle {
        Rc::clone(&self.layout)
    }
}

/// Puts back what [`Lending::lend`] lent when it is dropped.
struct GiveBack<'a, 'd> {
    slot: &'a dyn Slot,
    document: Option<LentDocument<'d>>,
    interaction: Option<&'d mut InteractionState>,
    state: &'a InteractionHandle,
    layout: Option<&'d mut Box<dyn LayoutQuery>>,
    layout_state: &'a LayoutHandle,
}

impl Drop for GiveBack<'_, '_> {
    fn drop(&mut self) {
        if let Some(document) = &mut self.document {
            self.slot.take(document);
        }
        if let Some(interaction) = self.interaction.take() {
            mem::swap(&mut *self.state.borrow_mut(), interaction);
        }
        if let Some(layout) = self.layout.take() {
            mem::swap(&mut *self.layout_state.borrow_mut(), layout);
        }
    }
}

trait Slot: DocSource {
    /// Puts `document` in the slot, if it is of the slot's type. Whether it did.
    fn put(&self, document: &mut LentDocument<'_>) -> bool;
    /// Gives back the document `put` took from `document`.
    fn take(&self, document: &mut LentDocument<'_>);
}

enum Lent<D> {
    Nothing,
    Mut(D),
    Shared(Arc<D>),
}

struct TypedSlot<D> {
    lent: RefCell<Lent<D>>,
    /// What the owner holds while its document is lent to be changed: the slot's when none is.
    stand_in: RefCell<Option<D>>,
}

impl<D: DomTree + Any> DocSource for TypedSlot<D> {
    fn read(&self) -> Option<Ref<'_, dyn DomTree>> {
        let lent = self.lent.try_borrow().ok()?;
        Ref::filter_map(lent, |lent| match lent {
            Lent::Nothing => None,
            Lent::Mut(document) => Some(document as &dyn DomTree),
            Lent::Shared(document) => Some(&**document as &dyn DomTree),
        })
        .ok()
    }

    fn write(&self) -> Option<RefMut<'_, dyn DomTree + 'static>> {
        let lent = self.lent.try_borrow_mut().ok()?;
        let mut document = RefMut::filter_map(lent, |lent| match lent {
            Lent::Mut(document) => Some(document as &mut dyn DomTree),
            Lent::Nothing | Lent::Shared(_) => None,
        })
        .ok()?;
        // the owner keeps a copy it lent when this moved
        document.note_write();
        Some(document)
    }

    fn any(&self) -> Option<Ref<'_, dyn Any>> {
        let lent = self.lent.try_borrow().ok()?;
        Ref::filter_map(lent, |lent| match lent {
            Lent::Nothing => None,
            Lent::Mut(document) => Some(document as &dyn Any),
            Lent::Shared(document) => Some(&**document as &dyn Any),
        })
        .ok()
    }
}

impl<D: DomTree + Any> Slot for TypedSlot<D> {
    fn put(&self, document: &mut LentDocument<'_>) -> bool {
        let mut lent = self.lent.borrow_mut();
        // one loan at a time: a second would put the first one's document out of reach
        if !matches!(*lent, Lent::Nothing) {
            return false;
        }
        match document {
            LentDocument::Mut(document) => {
                let Some(document) = document.downcast_mut::<D>() else {
                    return false;
                };
                let Some(mut stand_in) = self.stand_in.borrow_mut().take() else {
                    return false;
                };
                mem::swap(document, &mut stand_in);
                *lent = Lent::Mut(stand_in);
                true
            }
            LentDocument::Shared(document) => {
                let Some(document) = document.downcast_ref::<Arc<D>>() else {
                    return false;
                };
                *lent = Lent::Shared(Arc::clone(document));
                true
            }
        }
    }

    fn take(&self, document: &mut LentDocument<'_>) {
        let lent = mem::replace(&mut *self.lent.borrow_mut(), Lent::Nothing);
        if let (Lent::Mut(mut lent), LentDocument::Mut(document)) = (lent, document) {
            if let Some(document) = document.downcast_mut::<D>() {
                mem::swap(document, &mut lent);
                *self.stand_in.borrow_mut() = Some(lent);
            }
        }
    }
}
