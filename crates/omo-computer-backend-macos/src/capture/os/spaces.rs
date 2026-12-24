//! The SkyLight Space reads (hosted probe rows `copy-spaces` and `display-spaces`). They are
//! read-only: nothing here moves a window or changes a Space.

use std::ffi::{c_void, CStr};
use std::ptr;

use super::cf::{self, CfRef, Owned};
use super::symbols;
use super::Os;
use crate::capture::placement::{ManagedDisplay, SpaceFault, SpaceReader};

/// Every kind of Space: the current one, the others, and full-screen ones.
const ALL_SPACES: i32 = 0x7;

type MainConnection = unsafe extern "C" fn() -> i32;
type CopySpacesForWindows = unsafe extern "C" fn(i32, i32, CfRef) -> CfRef;
type CopyManagedDisplaySpaces = unsafe extern "C" fn(i32) -> CfRef;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberCreate(allocator: CfRef, kind: isize, value: *const c_void) -> CfRef;
    fn CFArrayCreate(
        allocator: CfRef,
        values: *const CfRef,
        count: isize,
        callbacks: *const c_void,
    ) -> CfRef;
    static kCFTypeArrayCallBacks: c_void;
}

impl SpaceReader for Os {
    fn window_spaces(&mut self, number: u32) -> Result<Vec<u64>, SpaceFault> {
        let copy: CopySpacesForWindows = symbol(c"SLSCopySpacesForWindows")?;
        let connection = connection()?;
        let windows = window_array(number).ok_or(SpaceFault::NoAnswer)?;
        // SAFETY: the resolved symbol has this signature; `windows` is a CFArray of CFNumbers.
        let spaces = Owned::new(unsafe { copy(connection, ALL_SPACES, windows.get()) })
            .ok_or(SpaceFault::NoAnswer)?;
        elements(spaces.get(), space_id).ok_or(SpaceFault::Malformed)
    }

    fn managed_displays(&mut self) -> Result<Vec<ManagedDisplay>, SpaceFault> {
        let copy: CopyManagedDisplaySpaces = symbol(c"SLSCopyManagedDisplaySpaces")?;
        let connection = connection()?;
        // SAFETY: the resolved symbol has this signature.
        let displays = Owned::new(unsafe { copy(connection) }).ok_or(SpaceFault::NoAnswer)?;
        elements(displays.get(), display).ok_or(SpaceFault::Malformed)
    }
}

fn symbol<F: Copy>(name: &CStr) -> Result<F, SpaceFault> {
    symbols::lookup(name).ok_or(SpaceFault::SymbolMissing)
}

fn connection() -> Result<i32, SpaceFault> {
    let main: MainConnection = symbol(c"SLSMainConnectionID")?;
    // SAFETY: the resolved symbol has this signature.
    match unsafe { main() } {
        0 => Err(SpaceFault::NoConnection),
        id => Ok(id),
    }
}

fn window_array(number: u32) -> Option<Owned> {
    let number = i64::from(number);
    // SAFETY: `number` is the signed 64-bit integer the kind names; the call copies it.
    let number = Owned::new(unsafe {
        CFNumberCreate(ptr::null(), cf::NUMBER_SINT64, (&raw const number).cast())
    })?;
    let value = number.get();
    // SAFETY: one live CF value, which the array retains through the CFType callbacks.
    Owned::new(unsafe {
        CFArrayCreate(
            ptr::null(),
            &raw const value,
            1,
            &raw const kCFTypeArrayCallBacks,
        )
    })
}

/// A display's record. An unreadable current Space costs this display only; an unreadable entry
/// in its list costs the whole read, because the missing id could be one another display claims.
fn display(record: CfRef) -> Option<ManagedDisplay> {
    Some(ManagedDisplay {
        current: field(record, c"Current Space").and_then(space_record),
        spaces: elements(field(record, c"Spaces")?, space_record)?,
    })
}

fn space_record(record: CfRef) -> Option<u64> {
    [c"id64", c"ManagedSpaceID"]
        .into_iter()
        .find_map(|name| field(record, name).and_then(space_id))
}

fn space_id(value: CfRef) -> Option<u64> {
    // SAFETY: plain call.
    let number = unsafe { CFNumberGetTypeID() };
    let id = cf::int(typed(value, number)?)?;
    u64::try_from(id).ok().filter(|id| *id != 0)
}

/// Every element of a CFArray read by `read`; `None` when one of them cannot be read.
fn elements<T>(array: CfRef, read: fn(CfRef) -> Option<T>) -> Option<Vec<T>> {
    // SAFETY: plain call.
    let array = typed(array, unsafe { CFArrayGetTypeID() })?;
    // SAFETY: `array` is a CFArray its owner keeps alive for this call.
    let count = unsafe { cf::CFArrayGetCount(array) };
    (0..count)
        // SAFETY: `index` is in bounds; the element is owned by the array.
        .map(|index| read(unsafe { cf::CFArrayGetValueAtIndex(array, index) }))
        .collect()
}

fn field(record: CfRef, name: &CStr) -> Option<CfRef> {
    // SAFETY: plain call.
    let record = typed(record, unsafe { CFDictionaryGetTypeID() })?;
    let value = cf::get(record, cf::cf_string(name)?.get());
    (!value.is_null()).then_some(value)
}

/// `value` when it is a live object of the CF type `id`.
fn typed(value: CfRef, id: usize) -> Option<CfRef> {
    // SAFETY: a non-null `value` is a live CF reference its container owns.
    (!value.is_null() && unsafe { cf::CFGetTypeID(value) } == id).then_some(value)
}

#[cfg(test)]
mod tests {
    use std::ffi::{c_void, CStr};
    use std::ptr;

    use super::{
        cf, display, elements, kCFTypeArrayCallBacks, space_id, space_record, symbol, window_array,
        CFArrayCreate, CFNumberCreate, CfRef, MainConnection, Owned, SpaceFault,
    };

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryCreate(
            allocator: CfRef,
            keys: *const CfRef,
            values: *const CfRef,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CfRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
    }

    fn number(value: i64) -> Owned {
        // SAFETY: `value` is the signed 64-bit integer the kind names; the call copies it.
        Owned::new(unsafe {
            CFNumberCreate(ptr::null(), cf::NUMBER_SINT64, (&raw const value).cast())
        })
        .expect("number")
    }

    fn array(values: &[&Owned]) -> Owned {
        let values: Vec<CfRef> = values.iter().map(|value| value.get()).collect();
        // SAFETY: live CF values, which the array retains through the CFType callbacks.
        Owned::new(unsafe {
            CFArrayCreate(
                ptr::null(),
                values.as_ptr(),
                values.len().cast_signed(),
                &raw const kCFTypeArrayCallBacks,
            )
        })
        .expect("array")
    }

    fn dictionary(entries: &[(&CStr, &Owned)]) -> Owned {
        let names: Vec<Owned> = entries
            .iter()
            .map(|(name, _)| cf::cf_string(name).expect("key"))
            .collect();
        let keys: Vec<CfRef> = names.iter().map(Owned::get).collect();
        let values: Vec<CfRef> = entries.iter().map(|(_, value)| value.get()).collect();
        // SAFETY: two arrays of `count` live CF values, retained through the CFType callbacks.
        Owned::new(unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len().cast_signed(),
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        })
        .expect("dictionary")
    }

    #[test]
    fn a_space_record_falls_back_past_an_unusable_id() {
        let (zero, three, seven) = (number(0), number(3), number(7));
        let text = cf::cf_string(c"7").expect("string");
        let read = |entries: &[(&CStr, &Owned)]| space_record(dictionary(entries).get());
        assert_eq!(
            read(&[(c"id64", &three), (c"ManagedSpaceID", &seven)]),
            Some(3)
        );
        assert_eq!(read(&[(c"ManagedSpaceID", &seven)]), Some(7));
        assert_eq!(
            read(&[(c"id64", &zero), (c"ManagedSpaceID", &seven)]),
            Some(7)
        );
        assert_eq!(
            read(&[(c"id64", &text), (c"ManagedSpaceID", &seven)]),
            Some(7)
        );
        assert_eq!(read(&[(c"id64", &zero)]), None);
    }

    #[test]
    fn an_unreadable_current_space_costs_less_than_an_unreadable_entry() {
        let (three, seven) = (number(3), number(7));
        let first = dictionary(&[(c"id64", &three)]);
        let second = dictionary(&[(c"id64", &seven)]);
        let empty = dictionary(&[]);
        let spaces = array(&[&first, &second]);
        let read = |entries: &[(&CStr, &Owned)]| {
            display(dictionary(entries).get()).map(|display| (display.current, display.spaces))
        };
        assert_eq!(
            read(&[(c"Current Space", &second), (c"Spaces", &spaces)]),
            Some((Some(7), vec![3, 7]))
        );
        assert_eq!(read(&[(c"Spaces", &spaces)]), Some((None, vec![3, 7])));
        let broken = array(&[&first, &empty]);
        assert_eq!(
            read(&[(c"Current Space", &second), (c"Spaces", &broken)]),
            None
        );
    }

    #[test]
    fn an_absent_symbol_is_a_typed_fault() {
        let absent = symbol::<MainConnection>(c"SLSOmoNoSuchSymbol");
        assert_eq!(absent.err(), Some(SpaceFault::SymbolMissing));
    }

    #[test]
    fn a_null_copy_result_is_none() {
        assert!(Owned::new(std::ptr::null()).is_none());
    }

    #[test]
    fn only_an_array_of_nonzero_numbers_reads_as_space_ids() {
        let ids = |number| window_array(number).map(|a| elements(a.get(), space_id));
        assert_eq!(ids(u32::MAX), Some(Some(vec![u64::from(u32::MAX)])));
        assert_eq!(ids(0), Some(None));
        let text = cf::cf_string(c"7").expect("string");
        assert_eq!(space_id(text.get()), None);
        assert_eq!(elements(text.get(), space_id), None);
    }
}
