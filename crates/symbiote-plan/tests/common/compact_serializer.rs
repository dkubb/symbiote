// Non-human-readable compact serializer probe shared by unit and property tests.

#[cfg(feature = "serde")]
pub(crate) struct CompactSerializer {
    pub(crate) fail_at: Option<usize>,
}

#[cfg(feature = "serde")]
#[derive(Debug)]
pub(crate) struct CompactSerError;

#[cfg(feature = "serde")]
impl core::fmt::Display for CompactSerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("compact ser error")
    }
}

#[cfg(feature = "serde")]
impl core::error::Error for CompactSerError {}

#[cfg(feature = "serde")]
impl serde::ser::Error for CompactSerError {
    fn custom<T: core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

#[cfg(feature = "serde")]
pub(crate) struct CompactSeq {
    fail_at: Option<usize>,
    count: usize,
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeSeq for CompactSeq {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_element<T: ?Sized + serde::Serialize>(
        &mut self,
        _v: &T,
    ) -> Result<(), Self::Error> {
        let idx = self.count;
        self.count += 1;
        if self.fail_at == Some(idx) { Err(CompactSerError) } else { Ok(()) }
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        if self.fail_at == Some(usize::MAX) { Err(CompactSerError) } else { Ok(self.count) }
    }
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeTuple for CompactSeq {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_element<T: ?Sized + serde::Serialize>(
        &mut self,
        v: &T,
    ) -> Result<(), Self::Error> {
        serde::ser::SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        serde::ser::SerializeSeq::end(self)
    }
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeTupleStruct for CompactSeq {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        serde::ser::SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        serde::ser::SerializeSeq::end(self)
    }
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeStruct for CompactSeq {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        _k: &'static str,
        v: &T,
    ) -> Result<(), Self::Error> {
        serde::ser::SerializeSeq::serialize_element(self, v)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        serde::ser::SerializeSeq::end(self)
    }
}

#[cfg(feature = "serde")]
impl serde::ser::Serializer for CompactSerializer {
    type Ok = usize;
    type Error = CompactSerError;
    type SerializeSeq = CompactSeq;
    type SerializeTuple = CompactSeq;
    type SerializeTupleStruct = CompactSeq;
    type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeMap = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeStruct = CompactSeq;
    type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerError>;

    fn is_human_readable(&self) -> bool {
        false
    }
    fn serialize_bool(self, _: bool) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_i8(self, _: i8) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_i16(self, _: i16) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_i32(self, _: i32) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_i64(self, _: i64) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_u8(self, _: u8) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_u16(self, _: u16) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_u32(self, _: u32) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_u64(self, _: u64) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_f32(self, _: f32) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_f64(self, _: f64) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_char(self, _: char) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_str(self, _: &str) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerError> {
        Ok(1)
    }
    fn serialize_none(self) -> Result<usize, CompactSerError> {
        Ok(0)
    }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, v: &T) -> Result<usize, CompactSerError> {
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<usize, CompactSerError> {
        Ok(0)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerError> {
        Ok(0)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<usize, CompactSerError> {
        Ok(0)
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<usize, CompactSerError> {
        v.serialize(self)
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
        Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerError> {
        Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, CompactSerError> {
        Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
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
        if self.fail_at == Some(999) {
            Err(CompactSerError)
        } else {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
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
