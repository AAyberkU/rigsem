//! Minimal RAII wrapper around Performance Data Helper (PDH) queries.
//!
//! Counters are added with their English names (`PdhAddEnglishCounterW`) so localized Windows
//! works. Wildcard instances (`(*)`) are re-expanded on every collection, so processes that
//! appear later are picked up. Rate counters (utilisation) need two collections before they
//! report a value, which is why owners keep their query open between calls.

use anyhow::{Result, bail};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::PCWSTR;

/// An open PDH query. Closing it (on drop) also frees its counters.
pub(super) struct Query(PDH_HQUERY);

// SAFETY: PDH query handles are not bound to the thread that created them.
unsafe impl Send for Query {}

/// A counter of one query. Only meaningful together with the `Query` that created it, which
/// is why reading goes through `Query::read`.
pub(super) struct Counter(PDH_HCOUNTER);

// SAFETY: as for `Query`.
unsafe impl Send for Counter {}

/// One instance of a wildcard counter.
pub(super) struct Sample {
    pub name: String,
    pub value: f64,
}

fn check(status: u32, what: &str) -> Result<()> {
    if status != 0 {
        bail!("{what} failed: PDH status 0x{status:08x}");
    }
    Ok(())
}

impl Query {
    /// Open a query on live data.
    pub fn open() -> Result<Query> {
        let mut handle = PDH_HQUERY::default();
        // SAFETY: a null data source selects live data; `handle` is a valid out pointer.
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut handle) };
        check(status, "PdhOpenQueryW")?;
        Ok(Query(handle))
    }

    /// Add a counter by its English path, e.g. `\GPU Engine(*)\Utilization Percentage`.
    pub fn add(&self, path: &str) -> Result<Counter> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut counter = PDH_HCOUNTER::default();
        // SAFETY: `wide` is NUL-terminated and outlives the call; `counter` is a valid out pointer.
        let status = unsafe { PdhAddEnglishCounterW(self.0, PCWSTR(wide.as_ptr()), 0, &mut counter) };
        check(status, &format!("PdhAddEnglishCounterW({path})"))?;
        Ok(Counter(counter))
    }

    /// Take one sample of every counter in the query.
    pub fn collect(&self) -> Result<()> {
        // SAFETY: `self.0` is an open query.
        check(unsafe { PdhCollectQueryData(self.0) }, "PdhCollectQueryData")
    }

    /// Every instance of `counter` from the last collection, as doubles. Instances without a
    /// valid value yet (a rate counter's first sample, a process that just appeared) are skipped.
    pub fn read(&self, counter: &Counter) -> Result<Vec<Sample>> {
        for _ in 0..4 {
            let (mut size, mut count) = (0u32, 0u32);
            // SAFETY: a null buffer with size 0 asks only for the required size.
            let status = unsafe { PdhGetFormattedCounterArrayW(counter.0, PDH_FMT_DOUBLE, &mut size, &mut count, None) };
            if status == 0 {
                return Ok(Vec::new());
            }
            if status != PDH_MORE_DATA {
                check(status, "PdhGetFormattedCounterArrayW")?;
            }
            // u64 storage keeps the item array 8-byte aligned; names follow the items.
            let mut buf = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
            // SAFETY: `buf` is writable, aligned for the item struct and at least `size` bytes.
            let status = unsafe {
                PdhGetFormattedCounterArrayW(counter.0, PDH_FMT_DOUBLE, &mut size, &mut count, Some(buf.as_mut_ptr().cast()))
            };
            match status {
                0 => return Ok(decode(&buf, count)),
                PDH_MORE_DATA => continue,
                other => check(other, "PdhGetFormattedCounterArrayW")?,
            }
        }
        bail!("PdhGetFormattedCounterArrayW kept growing")
    }
}

/// Decode `count` items that PDH wrote at the start of `buf`.
fn decode(buf: &[u64], count: u32) -> Vec<Sample> {
    let fits = size_of_val(buf) / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let count = (count as usize).min(fits);
    // SAFETY: PDH filled the buffer with `count` initialised items (clamped to fit above), and
    // the buffer is aligned for them.
    let items = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(), count) };
    items
        .iter()
        .filter(|item| matches!(item.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA))
        .filter_map(|item| {
            // SAFETY: szName points at a NUL-terminated name inside `buf`, which is alive here.
            let name = unsafe { item.szName.to_string() }.ok()?;
            // SAFETY: PDH_FMT_DOUBLE was requested, so the union holds a double.
            let value = unsafe { item.FmtValue.Anonymous.doubleValue };
            Some(Sample { name, value })
        })
        .collect()
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: the query is open and closed exactly once, here.
        unsafe { PdhCloseQuery(self.0) };
    }
}
