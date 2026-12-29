use alloc::{
    collections::BTreeMap,
    vec::Vec,
};
use core::{
    borrow::Borrow,
    cmp::Ord,
    fmt,
};

use derive_getters::Getters;

/// Реализация политики вытеснения давно неиспользуемых данных
/// ([Least Recently Used (LRU)](https://en.wikipedia.org/wiki/Cache_replacement_policies#LRU)).
///
/// Предполагает, что ключ `K` и значение `V` --- легковесные типы.
/// А сам кэш хранит своё содержимое где-то в другом месте.
#[derive(Clone, Debug)]
pub struct Lru<K, V>
where
    K: Clone + Ord,
    V: Clone,
{
    /// Отображение ключей в индексы, по которым хранятся узлы со значениями.
    /// То есть, значения [`Lru::map`] --- это индексы в [`Lru::nodes`].
    map: BTreeMap<K, usize>,

    /// Хранилище для узлов, отображающих ключи в значения.
    /// Эти же узлы провязаны в LRU--очередь на основе двусвязного списка.
    /// LRU--очередь перечисляет узлы в порядке их последнего использования,
    /// от дольше всего не использовавшегося до использованного последним.
    nodes: Vec<Node<K, V>>,

    /// Голова LRU--очереди --- узел, который не использовался дольше всего.
    head: Option<usize>,

    /// Хвост LRU--очереди --- узел, который использовался последним.
    tail: Option<usize>,

    /// Статистика работы политики вытеснения LRU.
    stats: Stats,
}

/// Узел LRU--очереди.
///
/// LRU--очередь перечисляет узлы в порядке их последнего использования,
/// от дольше всего не использовавшегося до использованного последним.
#[derive(Clone, Debug)]
struct Node<K, V> {
    /// Ключ.
    key: K,

    /// Значение.
    value: V,

    /// Предыдущий узел, он использовался последний раз перед последним использованием текущего.
    /// Хранится как индекс в [`Lru::nodes`].
    prev: Option<usize>,

    /// Следующий узел, он использовался последний раз после последнего использования текущего.
    /// Хранится как индекс в [`Lru::nodes`].
    next: Option<usize>,
}

impl<K, V> Lru<K, V>
where
    K: Clone + Ord,
    V: Clone,
{
    /// Создаёт LRU--кэш с ограничением на ёмкость `capacity`.
    ///
    /// # Panics
    ///
    /// Паникует, если ограничение на ёмкость нулевое.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);

        Self {
            nodes: Vec::with_capacity(capacity),
            map: BTreeMap::new(),
            head: None,
            tail: None,
            stats: Stats::default(),
        }
    }

    /// Статистика работы политики вытеснения LRU.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Сохраняет в кэш заданную пару ключ--значение.
    /// Обновляет время доступа к записи, если она есть.
    /// Возвращает:
    ///   - Пару ключ--значение, которую при этом пришлось вытеснить из кэша,
    ///     если до операции уже было достигнуто ограничение на его текущую ёмкость.
    ///   - [`None`], если ограничение на текущую ёмкость кэша
    ///     не было достигнуто на момент начала операции.
    pub fn insert(
        &mut self,
        key: K,
        value: V,
    ) -> Option<(K, V)> {
        if let Some(&old_index) = self.map.get(&key) {
            self.move_to_tail(old_index);
            self.nodes[old_index].value = value;
            return None
        }

        let is_full = self.nodes.len() == self.nodes.capacity();
        let evicted = if is_full {
            self.evict()
        } else {
            None
        };

        let new_node_index = self.nodes.len();
        self.map.insert(key.clone(), new_node_index);

        let new_node = Node::<K, V> {
            key,
            value,
            prev: self.tail,
            next: None,
        };

        self.nodes.push(new_node);
        self.set_next_in_prev(new_node_index, Some(new_node_index));
        self.tail = Some(new_node_index);

        evicted
    }

    /// Возвращает значение для заданного ключа `key`,
    /// или [`None`], если соответствующей записи нет.
    /// Обновляет время доступа к записи, если она есть.
    pub fn get<Q>(
        &mut self,
        key: &Q,
    ) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord,
    {
        if let Some(&old_index) = self.map.get(key) {
            self.stats.hits += 1;

            let result = self.nodes[old_index].value.clone();
            self.move_to_tail(old_index);

            return Some(result)
        }

        self.stats.misses += 1;
        return None
    }

    fn move_to_tail(
        &mut self,
        index: usize
    ) {
        if self.tail == Some(index) {
            return
        }

        self.set_next_in_prev(index, self.nodes[index].next);
        self.set_prev_in_next(index, self.nodes[index].prev);

        let node = &mut self.nodes[index];

        node.next = None;
        node.prev = self.tail;

        self.set_next_in_prev(index, Some(index));
        self.tail = Some(index);
    }

    /// Удаляет из кэша запись с заданным ключом `key`, если она есть.
    /// Возвращает:
    ///   - Значение для удалённого ключа.
    ///   - [`None`], если по ключу `key` в кэше ничего не найдено.
    pub fn remove<Q>(
        &mut self,
        key: &Q,
    ) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Ord,
    {
        let node_index = self.map.remove(key)?;

        self.set_next_in_prev(node_index, self.nodes[node_index].next);
        self.set_prev_in_next(node_index, self.nodes[node_index].prev);

        let removed = self.nodes.swap_remove(node_index);

        if self.nodes.len() != node_index {
            let index = self.map.get_mut::<K>(&self.nodes[node_index].key).unwrap();
            *index = node_index;

            self.set_next_in_prev(node_index, Some(node_index));
            self.set_prev_in_next(node_index, Some(node_index));
        }

        Some((removed.key, removed.value))
    }

    /// Удаляет из кэша запись, которая не обновлялась дольше всех остальных.
    /// Возвращает удалённую пару ключ--значение.
    fn evict(&mut self) -> Option<(K, V)> {
        let id = self.head?;

        self.stats.evictions += 1;
        self.remove_node(id)
    }

    /// Удаляет из кэша запись по её индексу `id` в [`Lru::nodes`].
    /// Возвращает удалённую пару ключ--значение.
    fn remove_node(
        &mut self,
        id: usize,
    ) -> Option<(K, V)> {
        if id >= self.nodes.len() {
            return None
        }

        let key = self.nodes[id].key.clone();
        
        self.remove(&key)
    }

    /// Устанавливает в `next` ссылку [`Node::next`] узла,
    /// который предшествует узлу номер `id` в структуре очереди,
    /// либо обновляет [`Lru::head`], если предшествующего узла нет.
    fn set_next_in_prev(
        &mut self,
        id: usize,
        next: Option<usize>,
    ) {
        let prev = self.nodes[id].prev;

        if let Some(prev_index) = prev {
            self.nodes[prev_index].next = next;
        } else {
            self.head = next;
        }
    }

    /// Устанавливает в `prev` ссылку [`Node::prev`] узла,
    /// который следует за узлом номер `id` в структуре очереди,
    /// либо обновляет [`Lru::tail`], если следующего узла нет.
    fn set_prev_in_next(
        &mut self,
        id: usize,
        prev: Option<usize>,
    ) {
        let next = self.nodes[id].next;

        if let Some(next_index) = next {
            self.nodes[next_index].prev = prev;
        } else {
            self.tail = prev;
        }
    }

    /// Проверяет внутренние инварианты LRU--кэша
    ///
    /// # Panics
    ///
    /// Паникует, если инварианты нарушены.
    pub fn validate(&self) {
        let mut curr = self.head;
        let mut prev = None;
        let mut tail = None;
        let mut count = 0;

        assert_eq!(self.nodes.len(), self.map.len());
        assert!(self.nodes.len() <= self.nodes.capacity());

        while let Some(id) = curr {
            assert!(count < self.nodes.len());
            assert!(id < self.nodes.len());

            let node = &self.nodes[id];

            assert_eq!(node.prev, prev);
            assert_eq!(self.map.get(&node.key), Some(&id));

            prev = curr;
            curr = node.next;
            if curr.is_none() {
                tail = Some(id);
            }

            count += 1;
        }

        assert_eq!(self.tail, tail);
    }
}

impl<K, V> fmt::Display for Lru<K, V>
where
    K: Clone + Ord + fmt::Display,
    V: Clone + fmt::Display,
{
    fn fmt(
        &self,
        formatter: &mut fmt::Formatter,
    ) -> fmt::Result {
        write!(
            formatter,
            "head: {:?}, tail: {:?}, lru: [",
            self.head, self.tail,
        )?;

        let mut separator = "";
        let mut curr = self.head;

        while let Some(id) = curr {
            let node = &self.nodes[id];

            write!(
                formatter,
                "{}{{id: {}, key: {}, value: {}, prev: {:?}, next: {:?}}}",
                separator, id, node.key, node.value, node.prev, node.next,
            )?;

            curr = node.next;
            separator = ", ";
        }

        write!(formatter, "], map: {{")?;

        separator = "";
        for (key, id) in self.map.iter() {
            let value = &self.nodes[*id].value;
            write!(formatter, "{separator}{key} -> {value} [{id}]")?;
            separator = ", ";
        }

        write!(formatter, "}}")
    }
}

/// Статистика работы политики вытеснения LRU.
#[derive(Clone, Copy, Default, Debug, Eq, Getters, PartialEq)]
pub struct Stats {
    /// Количество вытеснений.
    evictions: usize,

    /// Количество попаданий в кэш.
    hits: usize,

    /// Количество промахов мимо кэша.
    misses: usize,
}
