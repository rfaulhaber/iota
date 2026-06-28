use crate::buffer::{Buffer, BufferId};
use slotmap::SlotMap;

#[derive(Debug)]
pub struct EditorState {
    buffers: SlotMap<BufferId, Buffer>,
}

impl Default for EditorState {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorState {
    pub fn new() -> Self {
        Self {
            buffers: SlotMap::with_key(),
        }
    }

    pub fn create_buffer(&mut self, buffer: Buffer) -> BufferId {
        self.buffers.insert(buffer)
    }

    pub fn create_buffer_from_text(&mut self, text: &str) -> BufferId {
        self.buffers.insert(Buffer::from(text))
    }

    pub fn close_buffer(&mut self, id: BufferId) -> Option<Buffer> {
        self.buffers.remove(id)
    }

    pub fn buffer(&self, id: BufferId) -> Option<&Buffer> {
        self.buffers.get(id)
    }

    pub fn buffer_mut(&mut self, id: BufferId) -> Option<&mut Buffer> {
        self.buffers.get_mut(id)
    }

    pub fn buffer_ids(&self) -> impl Iterator<Item = BufferId> {
        self.buffers.keys()
    }
}
