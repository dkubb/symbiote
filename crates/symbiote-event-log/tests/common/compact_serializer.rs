//! Minimal non-human-readable Serde serializer for testing compact `EventId` serialization.

#[derive(Debug)]
pub(crate) struct CompactSerError;

impl core::fmt::Display for CompactSerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("compact ser error")
    }
}

impl core::error::Error for CompactSerError {}

impl serde::ser::Error for CompactSerError {
    fn custom<T: core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

pub(crate) struct CompactStruct {
    fields: usize,
    fail_at: Option<usize>,
}

impl serde::ser::SerializeStruct for CompactStruct {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        _key: &'static str,
        _value: &T,
    ) -> Result<(), CompactSerError> {
        use serde::ser::Error as _;

        if self.fail_at == Some(self.fields) {
            return Err(CompactSerError::custom("field error"));
        }
        self.fields += 1;
        Ok(())
    }

    fn end(self) -> Result<usize, CompactSerError> {
        Ok(self.fields)
    }
}

pub(crate) struct CompactSerializer {
    pub(crate) fail_at: Option<usize>,
}

impl serde::ser::Serializer for CompactSerializer {
    type Ok = usize;
    type Error = CompactSerError;
    type SerializeSeq = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTuple = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleStruct = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeMap = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeStruct = CompactStruct;
    type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerError>;

    fn is_human_readable(&self) -> bool {
        false
    }
    fn serialize_bool(self, _: bool) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i8(self, _: i8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i16(self, _: i16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i32(self, _: i32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i64(self, _: i64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u8(self, _: u8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u16(self, _: u16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u32(self, _: u32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u64(self, _: u64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f32(self, _: f32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f64(self, _: f64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_char(self, _: char) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_str(self, _: &str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_none(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, CompactSerError> {
        if self.fail_at == Some(usize::MAX) {
            return Err(CompactSerError);
        }
        Ok(CompactStruct { fields: 0, fail_at: self.fail_at })
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, CompactSerError> {
        Err(CompactSerError)
    }
}
