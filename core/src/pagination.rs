use es_entity::{Page, PaginatedQueryArgs, PaginatedQueryRet};

/// Consume a page without cloning its entities or reconstructing the continuation cursor.
pub(crate) trait PageExt<T, C> {
    fn into_parts(self) -> (Vec<T>, Option<PaginatedQueryArgs<C>>);
    fn into_entities(self) -> Vec<T>
    where
        Self: Sized,
    {
        self.into_parts().0
    }
}

impl<T, C> PageExt<T, C> for PaginatedQueryRet<T, C> {
    fn into_parts(self) -> (Vec<T>, Option<PaginatedQueryArgs<C>>) {
        match self.into_page() {
            Page::Last { entities } => (entities, None),
            Page::HasNext { entities, next } => (entities, Some(next.into())),
        }
    }
}
