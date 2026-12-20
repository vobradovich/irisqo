//! The pages of the lists of the API: by a key of their rows, not by offset.

use serde::Serialize;
use utoipa::{
    PartialSchema,
    openapi::{Array, Ref, RefOr, Schema, Type, schema::SchemaType},
};

use super::{FromQuery, PageSize, Params};

/// The page of a list by name.
#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NamePaging {
    /// The `next_cursor` of the previous page.
    pub(crate) cursor: Option<String>,
    /// The size of a page: 100 when absent, 1000 at most.
    #[param(value_type = i32, minimum = 1, maximum = 1000, required = false)]
    pub(crate) limit: PageSize<1000, 100>,
}

impl FromQuery for NamePaging {
    fn from_query(p: &mut Params<'_>) -> Self {
        NamePaging {
            cursor: p.text("cursor"),
            limit: PageSize::read(p),
        }
    }
}

impl NamePaging {
    /// The page of `rows`, read after `cursor` with `limit.with_next()` rows.
    pub fn page<T: Cursor<Cursor = String>>(&self, rows: Vec<T>) -> CursorPage<T> {
        CursorPage::new(self.limit, self.cursor.clone(), rows)
    }
}

/// Cuts the rows, read with one more than `size`, to a page: is there a next one.
#[must_use = "a page with more rows links the next one"]
pub(crate) fn cut_page<T>(rows: &mut Vec<T>, size: usize) -> bool {
    let more = rows.len() > size;
    rows.truncate(size);
    more
}

/// A row of a list, by what its pages start after.
pub trait Cursor {
    /// An id or a name.
    type Cursor: Serialize + PartialSchema;

    fn cursor(&self) -> Self::Cursor;
}

/// A page by a key of its rows, not by offset: new rows do not shift the next page.
#[derive(Serialize, utoipa::ToSchema)]
pub struct CursorPage<T: Cursor> {
    limit: i32,
    #[schema(schema_with = this_cursor::<T>)]
    cursor: Option<T::Cursor>,
    #[schema(schema_with = next_cursor::<T>)]
    next_cursor: Option<T::Cursor>,
    #[schema(schema_with = rows::<T>)]
    data: Vec<T>,
}

impl<T: Cursor> CursorPage<T> {
    /// Of `data` read with one more than `limit`: it tells whether there is a next page.
    pub fn new<const MAX: u16, const DEFAULT: u16>(
        limit: PageSize<MAX, DEFAULT>,
        cursor: Option<T::Cursor>,
        mut data: Vec<T>,
    ) -> Self {
        let more = cut_page(&mut data, limit.rows());
        CursorPage {
            limit: limit.get(),
            cursor,
            next_cursor: data.last().filter(|_| more).map(T::cursor),
            data,
        }
    }

    /// The next page when this one is the last of what was read, but not all was.
    #[must_use]
    pub fn or_next(mut self, next: Option<T::Cursor>) -> Self {
        self.next_cursor = self.next_cursor.or(next);
        self
    }
}

/// `cursor`: utoipa drops the description and the null of an `Option` of a generic argument.
fn this_cursor<T: Cursor>() -> RefOr<Schema> {
    nullable::<T::Cursor>("The `cursor` of this page, null on the first one.")
}

fn next_cursor<T: Cursor>() -> RefOr<Schema> {
    nullable::<T::Cursor>("The `cursor` of the next page, null on the last one.")
}

fn nullable<C: PartialSchema>(description: &str) -> RefOr<Schema> {
    let mut schema = C::schema();
    if let RefOr::T(Schema::Object(object)) = &mut schema {
        if let SchemaType::Type(kind) = object.schema_type.clone() {
            object.schema_type = SchemaType::from_iter([kind, Type::Null]);
        }
        object.description = Some(description.to_owned());
    }
    schema
}

/// `data` as a `$ref` to the row, so a generator makes one class of it: utoipa inlines a generic
/// argument.
fn rows<T: utoipa::ToSchema>() -> RefOr<Schema> {
    Array::new(Ref::from_schema_name(T::name())).into()
}
