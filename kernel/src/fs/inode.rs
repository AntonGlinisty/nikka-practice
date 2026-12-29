use core::{
    cmp::{
        self,
        Ordering,
    },
    fmt,
    iter::Filter,
    mem::{
        self,
        MaybeUninit,
    },
    ops::Add,
};

use chrono::{
    DateTime,
    Utc,
};
use static_assertions::const_assert;

use ku::{
    error::{
        Error::{
            FileExists,
            FileNotFound,
            InvalidArgument,
            NoDisk,
            NotDirectory,
            NotFile,
        },
        Result,
    },
    memory::{
        Block,
        Virt,
        size::Size,
    },
    time,
};

use super::{
    BLOCK_SIZE,
    bitmap::Bitmap,
    block_cache::{
        BlockCache,
        Cache,
    },
    directory_entry::DirectoryEntry,
};

// Used in docs.
#[allow(unused)]
use ku::error::Error;

/// Тип объекта с данными --- [inode](https://en.wikipedia.org/wiki/Inode).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(usize)]
pub enum Kind {
    /// Файл.
    #[default]
    File = 0,

    /// Директория.
    Directory = 1,
}

/// Метаинформация об объекте с данными --- [inode](https://en.wikipedia.org/wiki/Inode).
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub(super) struct Inode {
    /// Тип объекта с данными --- файл или директория.
    kind: Kind,

    /// Время последней модификации [`Inode`].
    modify_time: DateTime<Utc>,

    /// Размер данных в байтах.
    size: usize,

    /// Лес, отвечающий за отображение блоков [`Inode`]
    /// в номера блоков файловой системы.
    root_blocks: Forest,
}

impl Inode {
    /// Инициализирует [`Inode`] заданным типом `kind`.
    pub(super) fn init(
        &mut self,
        kind: Kind,
    ) {
        self.kind = kind;
        self.modify_time = time::now_ms();
        self.size = 0;
        self.root_blocks.fill(NO_BLOCK);
    }

    /// Тип объекта с данными --- файл или директория.
    pub(super) fn kind(&self) -> Kind {
        self.kind
    }

    /// Удаляет [`Inode`].
    pub(super) fn remove(
        &mut self,
        block_bitmap: &mut Bitmap,
    ) -> Result<()> {
        self.set_size(0, block_bitmap)?;
        assert!(self.root_blocks.iter().all(|&block| block == NO_BLOCK));

        Ok(())
    }

    /// Размер данных в байтах.
    pub(super) fn size(&self) -> usize {
        self.size
    }

    /// Устанавливает размер данных, за которые отвечает [`Inode`], в байтах.
    ///
    /// Если файл расширяется, то новые блоки с данными содержат нули.
    /// При необходимости выделяет или освобождает блоки через `block_bitmap`.
    /// Обновляет время последней модификации [`Inode`].
    ///
    /// Если новый размер `size` равен нулю, должен освободить все косвенные блоки,
    /// используемые в [`Inode::root_blocks`].
    pub(super) fn set_size(
        &mut self,
        size: usize,
        block_bitmap: &mut Bitmap,
    ) -> Result<()> {
        if size == 0 {
            for height in 0..MAX_HEIGHT {
                remove_tree(&mut self.root_blocks[height], height, block_bitmap)?;
            }
        } else if size < self.size {
            let new_count = size.div_ceil(BLOCK_SIZE);
            let old_count = self.size.div_ceil(BLOCK_SIZE);

            let block_cache = BlockCache::cache()?;
            for block_number in new_count..old_count {
                let entry = self.block_entry(block_number, None, block_cache)?;
                remove_tree(entry, 0, block_bitmap)?;
            }
        } else if size > self.size {
            if size > Self::max_size() {
                return Err(InvalidArgument)
            }

            let new_count = size.div_ceil(BLOCK_SIZE);
            let old_count = self.size.div_ceil(BLOCK_SIZE);

            let block_cache = BlockCache::cache()?;
            let offset = self.size % BLOCK_SIZE;

            if offset != 0 {
                let block = self.block(old_count - 1, block_cache)?;
                let bytes = unsafe { block.try_into_mut_slice::<u8>()? };
                bytes[offset..].fill(0);
            }

            for block_number in old_count..new_count {
                let entry = self.block_entry(block_number, Some(block_bitmap), block_cache)?;
                *entry = block_bitmap.allocate()?;

                let block = unsafe { BlockCache::emplace_block(*entry)? };
                unsafe { block.try_into_mut_slice::<u8>()? }.fill(0);
            }
        }

        self.size = size;
        self.modify_time = time::now_ms();
        Ok(())
    }

    /// Возвращает максимальный размер в байтах, которые может иметь файл.
    pub(super) fn max_size() -> usize {
        let max_blocks = leaf_count();

        max_blocks * BLOCK_SIZE
    }

    /// Время последней модификации [`Inode`].
    pub(super) fn modify_time(&self) -> DateTime<Utc> {
        self.modify_time
    }

    /// Находит занятую запись с именем `name` в директории.
    ///
    /// Возвращает ошибку [`Error::FileNotFound`], если такой записи нет.
    pub(super) fn find(
        &mut self,
        name: &str,
    ) -> Result<&mut DirectoryEntry> {
        self.find_entry(name, None).and_then(|entry| {
            if entry.is_free() {
                Err(FileNotFound)
            } else {
                Ok(entry)
            }
        })
    }

    /// Вставляет в директорию запись с именем `name` и возвращает ссылку на неё.
    /// Обновляет время модификации директории.
    ///
    /// Возвращает ошибку [`Error::FileExists`] если запись с таким именем уже есть.
    pub(super) fn insert(
        &mut self,
        name: &str,
        block_bitmap: &mut Bitmap,
    ) -> Result<&mut DirectoryEntry> {
        self.modify_time = time::now_ms();
        let item = self.find_entry(name, Some(block_bitmap))?;
        if !item.is_free() {
            return Err(FileExists)
        }

        item.set_name(name)?;

        Ok(item)
    }

    /// Возвращает итератор по занятым записям директории.
    pub(super) fn list(&mut self) -> Result<List<'_>> {
        Ok(List(self.iter()?.filter(|entry| !entry.is_free())))
    }

    /// Читает из файла по смещению `offset` в буфер `buffer` столько байт,
    /// сколько остаётся до конца файла или до конца буфера.
    ///
    /// Возвращает количество прочитанных байт.
    /// Если `offset` равен размеру файла, возвращает `0` прочитанных байт.
    ///
    /// Возвращает ошибки:
    ///
    /// - [`Error::NotFile`] если [`Inode`] не является файлом.
    /// - [`Error::InvalidArgument`] если `offset` превышает размер файла.
    pub(super) fn read(
        &mut self,
        offset: usize,
        buffer: &mut [u8],
    ) -> Result<usize> {
        if self.kind != Kind::File {
            return Err(NotFile)
        }

        if offset > self.size {
            return Err(InvalidArgument)
        } else if offset == self.size || buffer.is_empty() {
            return Ok(0)
        }

        let start_address = offset;
        let block_offset =  start_address % BLOCK_SIZE;
        let start_block = start_address.div_ceil(BLOCK_SIZE);

        let end_address = cmp::min(self.size, buffer.len() + offset);
        let end_block = end_address / BLOCK_SIZE;

        let cache = BlockCache::cache()?;

        let mut read = 0;

        if block_offset != 0 {
            let block = self.block(start_block - 1, cache)?;
            let bytes = unsafe { block.try_into_slice::<u8>()? };

            let size = cmp::min(BLOCK_SIZE - block_offset, end_address - start_address);
            buffer[0..size].copy_from_slice(&bytes[block_offset..(block_offset + size)]);
            read += size;
        }

        for block_number in start_block..end_block {
            let block = self.block(block_number, cache)?;
            let bytes = unsafe { block.try_into_slice::<u8>()? };

            buffer[read..(read + BLOCK_SIZE)].copy_from_slice(&bytes[0..BLOCK_SIZE]);
            read += BLOCK_SIZE;
        }

        if end_address - start_address > read {
            let block = self.block(end_block, cache)?;
            let bytes = unsafe { block.try_into_slice::<u8>()? };

            let size = end_address % BLOCK_SIZE;
            buffer[read..(read + size)].copy_from_slice(&bytes[0..size]);
            read += size;
        }

        Ok(read)
    }

    /// Записывает в файл по смещению `offset` байты из буфера `buffer`.
    /// При необходимости расширяет размер файла.
    /// Обновляет время модификации файла.
    ///
    /// Возвращает количество записанных байт.
    /// Если `offset` превышает размер файла, расширяет файл нулями до заданного `offset`.
    ///
    /// Возвращает ошибку [`Error::NotFile`] если [`Inode`] не является файлом.
    pub(super) fn write(
        &mut self,
        offset: usize,
        buffer: &[u8],
        block_bitmap: &mut Bitmap,
    ) -> Result<usize> {
        if self.kind != Kind::File {
            return Err(NotFile)
        }

        if offset.checked_add(buffer.len()).ok_or(InvalidArgument)? > self.size {
            self.set_size(offset + buffer.len(), block_bitmap)?;
        }

        let start_address = offset;
        let start_block = start_address.div_ceil(BLOCK_SIZE);

        let end_address = offset + buffer.len();
        let end_block = end_address / BLOCK_SIZE;

        let cache = BlockCache::cache()?;
        let mut write = 0;

        if start_address % BLOCK_SIZE != 0 {
            let block = self.block(start_block - 1, cache)?;
            let bytes = unsafe { block.try_into_mut_slice::<u8>()? };
            
            let size = cmp::min(end_address - start_address, BLOCK_SIZE - start_address % BLOCK_SIZE);
            bytes[(start_address % BLOCK_SIZE)..(start_address % BLOCK_SIZE + size)].copy_from_slice(&buffer[0..size]);
            write += size;
        }

        for block_number in start_block..end_block {
            let entry = self.block_entry(block_number, None, cache)?;
            let block = unsafe { BlockCache::emplace_block(*entry)? };
            let bytes = unsafe { block.try_into_mut_slice::<u8>()? };

            bytes[0..BLOCK_SIZE].copy_from_slice(&buffer[write..(write + BLOCK_SIZE)]);
            write += BLOCK_SIZE;
        }

        if end_address - start_address > write {
            let block = self.block(end_block, cache)?;
            let bytes = unsafe { block.try_into_mut_slice::<u8>()? };


            let size = end_address % BLOCK_SIZE;
            bytes[0..size].copy_from_slice(&buffer[write..(write + size)]);
            write += size;
        }

        self.modify_time = time::now_ms();
        Ok(write)
    }

    /// Находит занятую запись с именем `name` в директории.
    ///
    /// Если такой записи нет, возвращает свободную запись --- [`DirectoryEntry::is_free()`].
    /// Если и таких нет, и при этом `block_bitmap` является [`Some`],
    /// пробует расширить директорию и вернуть новую свободную запись.
    /// Иначе возвращает ошибку [`Error::FileNotFound`].
    fn find_entry(
        &mut self,
        name: &str,
        block_bitmap: Option<&mut Bitmap>,
    ) -> Result<&mut DirectoryEntry> {
        let mut iter = self.iter()?;
        let mut free_item = None;
        for item in iter.by_ref() { 
            if item.is_free() {
                free_item = Some(item);
            } else if item.name()? == name {
                return Ok(item)
            }
        }

        if let Some(free) = free_item {
            return Ok(free)
        }

        let bitmap = block_bitmap.ok_or(FileNotFound)?;

        iter.extend(bitmap)?;
        let item = iter.next().ok_or(FileNotFound)?;

        return Ok(item)
    }

    /// Возвращает итератор по всем записям директории, --- и занятым, и свободным.
    fn iter(&mut self) -> Result<Iter<'_>> {
        if self.kind == Kind::Directory {
            assert!(self.size.is_multiple_of(BLOCK_SIZE));

            Ok(Iter {
                block: Block::default(),
                block_number: 0,
                cache: BlockCache::cache()?,
                entry: 0,
                inode: self,
            })
        } else {
            Err(NotDirectory)
        }
    }

    /// По номеру блока `inode_block_number` внутри данных [`Inode`]
    /// возвращает ссылку на запись из метаданных этого [`Inode`].
    ///
    /// Эта запись предназначена для номера блока на диске,
    /// хранящего указанный блок данных [`Inode`].
    /// С помощью этого метода происходит отображение смещения внутри данных файла
    /// в номер блока на диске, хранящего эти данные.
    /// Номер `inode_block_number` равен смещению внутри данных файла,
    /// делённому на размер блока [`BLOCK_SIZE`].
    ///
    /// Если при обходе леса отображения блоков `Inode::root_blocks`
    /// встречается не выделенный косвенный блок, пробует выделить его с помощью `block_bitmap`.
    /// Если при этом `block_bitmap` равен [`None`], возвращает ошибку [`Error::NoDisk`].
    fn block_entry(
        &mut self,
        inode_block_number: usize,
        block_bitmap: Option<&mut Bitmap>,
        cache: Cache,
    ) -> Result<&mut usize> {
        let coordinates = find_leaf(inode_block_number)?;
        return traverse(&mut self.root_blocks, coordinates, block_bitmap, cache);
    }

    /// Возвращает блок в памяти блочного кэша,
    /// где хранится блок `inode_block_number` внутри данных [`Inode`].
    fn block(
        &mut self,
        inode_block_number: usize,
        cache: Cache,
    ) -> Result<Block<Virt>> {
        assert!(inode_block_number < self.size.div_ceil(BLOCK_SIZE));
        Ok(cache.block(*self.block_entry(inode_block_number, None, cache)?))
    }
}

impl fmt::Display for Inode {
    fn fmt(
        &self,
        formatter: &mut fmt::Formatter,
    ) -> fmt::Result {
        write!(
            formatter,
            "{{ {:?}, size: {} B = {}, modify: {} }}",
            self.kind(),
            self.size(),
            Size::bytes(self.size()),
            self.modify_time(),
        )
    }
}

/// Итератор по всем записям директории, --- и занятым, и свободным.
pub(super) struct Iter<'a> {
    /// Блок в памяти блочного кэша, внутри которого находится текущая позиция итератора.
    block: Block<Virt>,

    /// Номер блока внутри данных [`Inode`] для текущей позиции итератора.
    block_number: usize,

    /// Диапазон памяти для кэширования блоков.
    cache: Cache,

    /// Индекс [`DirectoryEntry`] внутри блока для текущей позиции итератора.
    entry: usize,

    /// [`Inode`] самой директории.
    inode: &'a mut Inode,
}

impl<'a> Iter<'a> {
    /// Расширяет директорию свободными записями на один блок.
    fn extend(
        &mut self,
        block_bitmap: &mut Bitmap,
    ) -> Result<()> {
        let block_number = self.inode.size() / BLOCK_SIZE;

        self.inode.set_size(self.inode.size() + BLOCK_SIZE, block_bitmap)?;

        let block = self.inode.block(block_number, self.cache)?;

        let entries = unsafe {
            block
                .try_into_mut_slice::<MaybeUninit<DirectoryEntry>>()
                .expect(Self::BAD_MEMORY_BLOCK)
                .assume_init_mut()
        };
        for entry in entries.iter_mut() {
            entry.set_free();
        }

        Ok(())
    }

    /// Блок виртуальных адресов не подходит для хранения массива [`DirectoryEntry`].
    /// Возможно, есть проблема с размером самой [`DirectoryEntry`] ---
    /// он должен делить [`BLOCK_SIZE`] нацело.
    const BAD_MEMORY_BLOCK: &'static str = "bad memory block for directory entries";
}

impl<'a> Iterator for Iter<'a> {
    type Item = &'a mut DirectoryEntry;

    fn next(&mut self) -> Option<Self::Item> {
        if self.block_number == self.inode.size() / BLOCK_SIZE {
            return None
        }

        if self.entry == 0 {
            self.block = self.inode.block(self.block_number, self.cache)
                .expect(Self::BAD_MEMORY_BLOCK);
        }


        let size = size_of::<DirectoryEntry>();
        let offset = self.entry * size;

        let entry_block = self.block
            .slice(offset..offset + size)
            .expect(Self::BAD_MEMORY_BLOCK);

        let result = unsafe {
            entry_block
                .try_into_mut::<DirectoryEntry>()
                .expect(Self::BAD_MEMORY_BLOCK)
        };

        if self.entry < BLOCK_SIZE / size - 1 {
            self.entry += 1;
        } else {
            self.entry = 0;
            self.block_number += 1;
        }

        Some(result)
    }
}

/// Итератор по занятым записям директории.
pub(super) struct List<'a>(Filter<Iter<'a>, fn(&&mut DirectoryEntry) -> bool>);

impl<'a> Iterator for List<'a> {
    type Item = &'a mut DirectoryEntry;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

/// Лес, отвечающий за отображение блоков [`Inode`]
/// в номера блоков файловой системы.
type Forest = [usize; MAX_HEIGHT];

/// Вспомогательная функция для обхода леса отображения блоков [`Inode`].
/// По заданному номеру блока с данными `leaf_number` выдает [`LeafCoordinates`]
/// с номером нужного дерева [`LeafCoordinates::tree`] в лесу [`Forest`], и номером листа
/// в этом дереве [`LeafCoordinates::leaf`], который соответствует листу `leaf_number` леса.
fn find_leaf(leaf_in_forest: usize) -> Result<LeafCoordinates> {
    let mut leaf_index = leaf_in_forest;
    for tree in 0..MAX_HEIGHT {
        let leaf_count = leaf_count_in_tree(tree);
        if leaf_index < leaf_count {
            return Ok(LeafCoordinates {
                leaf: leaf_index,
                tree,
            });
        }

        leaf_index -= leaf_count;
    }

    Err(InvalidArgument)
}

/// Полное количество листьев в лесу [`Forest`] ---
/// максимальное количество блоков в одном [`Inode`].
fn leaf_count() -> usize {
    (0 .. MAX_HEIGHT)
        .map(leaf_count_in_tree)
        .reduce(Add::add)
        .expect("the forest is empty")
}

/// Количество листьев в дереве высоты `tree_height`.
fn leaf_count_in_tree(tree_height: usize) -> usize {
    INDIRECT_BLOCK_ARITY.pow(tree_height.try_into().expect("the tree height is off the chart"))
}

/// Удаляет из леса отображения блоков [`Inode`] дерево или поддерево,
/// на которое указывает запись `node`.
/// Высота поддерева передаётся в `height`.
/// Освобождаемые косвенные блоки передаются в `block_bitmap`.
fn remove_tree(
    node: &mut usize,
    height: usize,
    block_bitmap: &mut Bitmap,
) -> Result<()> {
    if *node == NO_BLOCK {
        return Ok(())
    }

    if height == 0 {
        block_bitmap.set_free(*node);
        *node = NO_BLOCK;
        return Ok(())
    }
    
    let next = next_level(node, &mut None, BlockCache::cache()?)?;
    for item in next {
        remove_tree(item, height - 1, block_bitmap)?;
    }

    block_bitmap.set_free(*node);
    *node = NO_BLOCK;
    Ok(())
}

/// Обходит лес `forest` в поисках листа с координатами `leaf_coordinates`.
/// Возвращает ссылку на запись с номером соответствующего блока данных,
/// хранящуюся в [`Inode`] или в его косвенном блоке.
/// При необходимости, выделяет косвенные блоки --- узлы дерева --- из `block_bitmap`.
fn traverse<'a>(
    forest: &'a mut Forest,
    leaf_coordinates: LeafCoordinates,
    mut block_bitmap: Option<&mut Bitmap>,
    cache: Cache,
) -> Result<&'a mut usize> {
    let mut node = &mut forest[leaf_coordinates.tree];

    for height in (0..leaf_coordinates.tree).rev() {
        let children = next_level(node, &mut block_bitmap, cache)?;
        let index = (leaf_coordinates.leaf / leaf_count_in_tree(height))
            % INDIRECT_BLOCK_ARITY;

        node = &mut children[index];
    }

    Ok(node)
}

/// Возвращает срез потомков узла `node` в лесу отображения блоков [`Inode`].
/// При необходимости, то есть когда `*node` равен [`NO_BLOCK`],
/// выделяет косвенный блок для них из `block_bitmap` и заполняет его записями [`NO_BLOCK`].
fn next_level<'a>(
    node: &'a mut usize,
    block_bitmap: &mut Option<&mut Bitmap>,
    cache: Cache,
) -> Result<&'a mut [usize]> {
    if *node != NO_BLOCK {
        let block = cache.block(*node);
        return unsafe { block.try_into_mut_slice::<usize>() }
    }

    let bitmap = block_bitmap.as_deref_mut().ok_or(NoDisk)?;
    let new_block = bitmap.allocate()?;

    *node = new_block;

    let block = cache.block(*node);
    let slice = unsafe { block.try_into_mut_slice::<usize>()? };
    slice.fill(NO_BLOCK);

    Ok(slice)
}

/// Координаты листа в лесу.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LeafCoordinates {
    /// Номер листа в его дереве.
    leaf: usize,

    /// Номер дерева в лесу [`Forest`].
    tree: usize,
}

const_assert!(BLOCK_SIZE.is_multiple_of(mem::size_of::<usize>()));
const_assert!(BLOCK_SIZE.is_multiple_of(mem::size_of::<Inode>()));

/// Арность дерева отображения блоков.
const INDIRECT_BLOCK_ARITY: usize = BLOCK_SIZE / mem::size_of::<usize>();

/// Максимальная высота дерева отображения блоков.
const MAX_HEIGHT: usize = 4;

/// Зарезервированный номер блока, означающий что блок не выделен.
const NO_BLOCK: usize = 0;

#[doc(hidden)]
pub mod test_scaffolding {
    use ku::error::Result;

    use super::super::{
        block_cache::BlockCache,
        test_scaffolding::Bitmap,
    };

    use super::Kind;

    #[derive(Clone, Copy, Debug, Default)]
    pub struct Inode(pub(in super::super) super::Inode);

    impl Inode {
        pub fn new(kind: Kind) -> Self {
            Self(super::Inode {
                kind,
                ..Default::default()
            })
        }

        pub fn block_entry(
            &mut self,
            inode_block_number: usize,
            block_bitmap: &mut Bitmap,
        ) -> Result<&mut usize> {
            self.0.block_entry(
                inode_block_number,
                Some(&mut block_bitmap.0),
                BlockCache::cache()?,
            )
        }
    }
}
