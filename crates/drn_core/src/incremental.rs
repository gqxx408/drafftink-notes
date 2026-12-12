//! 脏 tile 增量保存（设计文档 §8）：未变元素复用已编码字节块，只有变化元素重新编码。
//! `.drn` 仍是单文件、CRC 覆盖全文件；「增量」指 CPU 编码工作量的增量，不做文件原地打补丁。

use crate::format::{
    build_index, element_tiles, encode_element, write_drn_encoded, DrnFile, Element,
    EncodedElement, TileEntry,
};
use crate::Result;
use std::collections::{HashMap, HashSet};

type Cache = HashMap<u64, (Element, EncodedElement)>;

#[derive(Default)]
pub struct IncrementalSaver {
    cache: Cache,
    index: Option<Vec<TileEntry>>,
    dirty_tiles: HashSet<(i32, i32)>,
    pending: Option<(Cache, Option<Vec<TileEntry>>)>,
    last_reused: usize,
}

impl IncrementalSaver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 新建 / 打开文档后丢弃旧缓存。
    pub fn reset(&mut self) {
        self.cache.clear();
        self.index = None;
        self.dirty_tiles.clear();
        self.pending = None;
        self.last_reused = 0;
    }

    /// 上次 encode 复用了多少元素的已编码字节块。
    pub fn last_reused(&self) -> usize {
        self.last_reused
    }

    pub fn dirty_tile_count(&self) -> usize {
        self.dirty_tiles.len()
    }

    /// 产出自上次成功保存以来的增量文件字节。调用方写完文件后才应 commit()。
    pub fn encode(&mut self, doc: &DrnFile) -> Result<Vec<u8>> {
        let current: HashMap<u64, &Element> = doc
            .elements
            .iter()
            .map(|element| (element.id, element))
            .collect();

        // 上次 encode 成功前尚未落盘的脏 tile；本次新算出的脏 tile 不能反过来把邻居也标脏。
        let prior_dirty = std::mem::take(&mut self.dirty_tiles);
        let mut current_dirty: HashSet<(i32, i32)> = HashSet::new();
        let mut dirty_ids: HashSet<u64> = HashSet::new();
        for element in &doc.elements {
            let unchanged = self
                .cache
                .get(&element.id)
                .map(|(old, _)| old == element)
                .unwrap_or(false);
            if !unchanged {
                dirty_ids.insert(element.id);
            }
        }
        // 已删除元素原来所在 tile 也要重建索引。
        for id in self.cache.keys() {
            if !current.contains_key(id) {
                dirty_ids.insert(*id);
            }
        }
        for id in &dirty_ids {
            if let Some((old, _)) = self.cache.get(id) {
                current_dirty.extend(element_tiles(old));
            }
            if let Some(element) = current.get(id) {
                current_dirty.extend(element_tiles(element));
            }
        }
        // 若元素落入之前标脏但尚未落盘的 tile，也要重新编码（防止 Guest 元素漂移）。
        if !prior_dirty.is_empty() {
            for element in &doc.elements {
                if element_tiles(element)
                    .iter()
                    .any(|tile| prior_dirty.contains(tile))
                {
                    dirty_ids.insert(element.id);
                }
            }
        }

        let mut encoded = Vec::with_capacity(doc.elements.len());
        let mut new_cache: Cache = HashMap::with_capacity(doc.elements.len());
        let mut reused = 0usize;
        for element in &doc.elements {
            let cached = if !dirty_ids.contains(&element.id) {
                self.cache.get(&element.id).map(|(_, block)| block.clone())
            } else {
                None
            };
            let block = match cached {
                Some(block) => {
                    reused += 1;
                    block
                }
                None => encode_element(element)?,
            };
            new_cache.insert(element.id, (element.clone(), block.clone()));
            encoded.push(block);
        }

        self.dirty_tiles = current_dirty;
        self.dirty_tiles.extend(prior_dirty);
        let need_index = doc.elements.len() > 5000 || self.index.is_some();
        let index = if need_index {
            if self.dirty_tiles.is_empty() {
                self.index.clone()
            } else {
                Some(build_index(doc))
            }
        } else {
            None
        };

        let mut bytes = Vec::new();
        write_drn_encoded(&mut bytes, doc, &encoded, index.as_deref())?;
        self.last_reused = reused;
        self.pending = Some((new_cache, index));
        Ok(bytes)
    }

    /// 文件成功落盘后调用，真正替换缓存并清空脏 tile。
    pub fn commit(&mut self) {
        if let Some((cache, index)) = self.pending.take() {
            self.cache = cache;
            self.index = index;
            self.dirty_tiles.clear();
        }
    }
}
