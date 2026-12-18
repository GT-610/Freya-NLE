//! Single-pixel frame I/O. Keep sparse signed pixels between draws and record
//! a batch per sequence position, not a Lua table or screen copy per pixel.

use super::{
    Arc, BTreeMap, CopyBudget, FRAME_REQUEST_MARKER, Gc, LuaError, LuaUserdata, Pixel,
    ScriptBufferTransfer, ScriptPixels, Table, Value, Vm, field, host_error, record_transfer,
    set_table_field,
};
use std::cell::RefCell;

// Bounds host allocations independently of the Lua heap, including the map
// nodes, write log and output batches. Larger than the raster instruction cap
// allows for an ordinary per-pixel loop.
const MAX_WRITES: usize = 1 << 20;

type Write = (u32, [u8; 4]);

#[derive(Default)]
pub(super) struct Batch(RefCell<Vec<Write>>);
impl LuaUserdata for Batch {}

impl Batch {
    pub fn take(&self) -> ScriptBufferTransfer {
        ScriptBufferTransfer::WriteFrame(self.0.take().into())
    }
}

#[derive(Default)]
struct FrameState {
    next: usize,
    current: Option<Arc<ScriptPixels>>,
    modified: BTreeMap<u32, Pixel>,
    writes: usize,
}

pub(super) struct FramePixels {
    pub size: (i64, i64),
    inputs: Vec<Arc<ScriptPixels>>,
    budget: CopyBudget,
    state: RefCell<FrameState>,
}

impl LuaUserdata for FramePixels {}

impl FramePixels {
    pub fn new(size: (i32, i32), inputs: &[Arc<ScriptPixels>], budget: CopyBudget) -> Self {
        Self {
            size: (size.0.into(), size.1.into()),
            inputs: inputs.to_vec(),
            budget,
            state: RefCell::default(),
        }
    }

    pub fn read(&self, vm: &mut Vm, index: u32) -> Result<Pixel, LuaError> {
        let mut state = self.state.borrow_mut();
        if let Some(&pixel) = state.modified.get(&index) {
            return Ok(pixel);
        }
        if state.current.is_none() {
            let input = self
                .inputs
                .get(state.next)
                .ok_or_else(|| host_error(vm, FRAME_REQUEST_MARKER))?;
            state.current = Some(Arc::clone(input));
            state.next += 1;
        }
        let image = state.current.as_ref().unwrap();
        Ok(Pixel::Rgba(image.rgba.as_chunks::<4>().0[index as usize]).opaque())
    }

    pub fn write(
        &self,
        vm: &mut Vm,
        host: Gc<Table>,
        index: u32,
        pixel: Pixel,
        mode: Option<u8>,
    ) -> Result<(), LuaError> {
        let pixel = match mode {
            None => pixel.opaque(),
            Some(_) if pixel.yc()[3] == 0 => return Ok(()),
            Some(0) if pixel.yc()[3] >= 4096 => pixel.opaque(),
            Some(mode) => pixel.over_frame(self.read(vm, index)?, mode),
        };
        let mut state = self.state.borrow_mut();
        if state.writes >= MAX_WRITES {
            return Err(host_error(vm, "frame pixel budget exceeded"));
        }
        self.budget.charge(vm, size_of::<Write>())?;
        state.writes += 1;
        state.modified.insert(index, pixel);
        // Use the ordinary transfer queue for both ordering and its limit.
        // A draw or another operation ends the previous batch.
        let (Value::Table(draws), Value::Table(ops)) =
            (field(vm, host, "draws"), field(vm, host, "buffer_ops"))
        else {
            return Err(host_error(vm, "script host state lost"));
        };
        let write = (index, pixel.rgba());
        if let Value::Table(last) = ops.get_int(ops.len())
            && matches!(field(vm, last, "after"), Value::Int(n) if n == draws.len())
            && let Value::Userdata(value) = field(vm, last, "operation")
            && let Some(batch) = value.downcast::<Batch>()
        {
            batch.0.borrow_mut().push(write);
            return Ok(());
        }
        let record = record_transfer(vm, host, "", Value::Nil)?;
        let batch = vm.create_userdata(Batch(vec![write].into()));
        set_table_field(vm, record, "operation", batch)
    }
}

/// A draw onto the screen can cover any modified pixel. The next read will
/// ask for a new snapshot including both the earlier writes and that draw.
pub(super) fn invalidate(vm: &mut Vm, host: Gc<Table>) {
    if let Value::Userdata(value) = field(vm, host, "frame_pixels") {
        let mut state = value.downcast::<FramePixels>().unwrap().state.borrow_mut();
        state.current = None;
        state.modified.clear();
    }
}
