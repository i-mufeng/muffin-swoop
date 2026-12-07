//! 每帧共用的派生数据：列表里可见的任务（过滤、搜索、排序后）和侧栏计数。
//! 快照每次刷新算一次；同一份快照下筛选条件不变就直接复用，不再每帧克隆、排序多遍。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use swoop_core::{QueueId, TaskId, TaskSnapshot};

use crate::categories::Categories;
use crate::task_transfer::SortOrder;
use crate::ui::Filter;

#[derive(Clone, PartialEq)]
struct VisibleKey {
    generation: u64,
    filter: Filter,
    search: String,
    queue: Option<QueueId>,
    category: Option<String>,
    sort: SortOrder,
}

#[derive(Default)]
pub struct ViewCache {
    /// 快照代数：`logic` 每刷新一次快照加一
    generation: u64,
    counted: Option<u64>,
    visible_key: Option<VisibleKey>,
    visible: Vec<TaskSnapshot>,
    rules: Option<Categories>,
    /// 任务命中的分类规则下标；键里带链接和文件名的哈希，探测后改了文件名会重新分类
    classified: HashMap<TaskId, (u64, Option<usize>)>,
    filter_counts: [usize; Filter::ALL.len()],
    category_counts: Vec<usize>,
}

fn identity(task: &TaskSnapshot) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    task.url.hash(&mut hasher);
    task.file_name.hash(&mut hasher);
    hasher.finish()
}

impl ViewCache {
    pub fn snapshot_changed(&mut self) {
        self.generation += 1;
    }

    /// 侧栏「任务」各项的数量
    pub fn filter_count(&self, filter: Filter) -> usize {
        Filter::ALL.iter().position(|f| *f == filter).map_or(0, |i| self.filter_counts[i])
    }

    /// 第 `index` 条分类规则下的任务数
    pub fn category_count(&self, index: usize) -> usize {
        self.category_counts.get(index).copied().unwrap_or(0)
    }

    /// 本帧的可见任务；调用前先 [`ViewCache::refresh_visible`]
    pub fn visible(&self) -> &[TaskSnapshot] {
        &self.visible
    }

    /// 临时取走可见列表（画列表时还要可变借用整个应用），画完用 [`ViewCache::restore_visible`] 放回
    pub fn take_visible(&mut self) -> Vec<TaskSnapshot> {
        std::mem::take(&mut self.visible)
    }

    pub fn restore_visible(&mut self, visible: Vec<TaskSnapshot>) {
        self.visible = visible;
    }

    /// 分类结果和侧栏计数；快照和规则都没变时什么也不做
    pub fn refresh_counts(&mut self, tasks: &[TaskSnapshot], categories: &Categories) {
        if self.rules.as_ref() != Some(categories) {
            self.rules = Some(categories.clone());
            self.classified.clear();
            self.counted = None;
            self.visible_key = None;
        }
        if self.counted == Some(self.generation) {
            return;
        }
        self.counted = Some(self.generation);
        let mut present = HashMap::with_capacity(tasks.len());
        for task in tasks {
            let key = identity(task);
            let index = match self.classified.get(&task.id) {
                Some((cached, index)) if *cached == key => *index,
                _ => categories
                    .classify(&task.url, Some(&task.file_name))
                    .and_then(|rule| categories.rules.iter().position(|r| r.name == rule.name)),
            };
            present.insert(task.id, (key, index));
        }
        self.classified = present;
        self.filter_counts = Filter::ALL.map(|f| tasks.iter().filter(|t| f.matches(&t.status)).count());
        self.category_counts = vec![0; categories.rules.len()];
        for (_, index) in self.classified.values() {
            if let Some(count) = index.and_then(|i| self.category_counts.get_mut(i)) {
                *count += 1;
            }
        }
    }

    /// 按当前过滤器、队列、分类、搜索词和排序算出可见任务；条件和快照都没变时复用上一次的结果
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_visible(
        &mut self,
        tasks: &[TaskSnapshot],
        categories: &Categories,
        queues: &[swoop_core::QueueSnapshot],
        filter: Filter,
        search: &str,
        queue: Option<QueueId>,
        category: Option<&str>,
        sort: SortOrder,
    ) {
        self.refresh_counts(tasks, categories);
        let key = VisibleKey {
            generation: self.generation,
            filter,
            search: search.to_string(),
            queue,
            category: category.map(str::to_string),
            sort,
        };
        if self.visible_key.as_ref() == Some(&key) {
            return;
        }
        let q = search.trim().to_lowercase();
        let members = queue.map(|id| {
            queues
                .iter()
                .find(|queue| queue.id == id)
                .map(|queue| queue.task_ids.iter().copied().collect::<std::collections::HashSet<_>>())
                .unwrap_or_default()
        });
        let category = category.and_then(|name| categories.rules.iter().position(|rule| rule.name == name));
        let mut visible: Vec<TaskSnapshot> = tasks
            .iter()
            .filter(|t| members.as_ref().is_none_or(|members| members.contains(&t.id)))
            .filter(|t| filter.matches(&t.status))
            .filter(|t| {
                key.category.is_none()
                    || (category.is_some() && self.classified.get(&t.id).is_some_and(|(_, index)| *index == category))
            })
            .filter(|t| q.is_empty() || t.file_name.to_lowercase().contains(&q) || t.url.to_lowercase().contains(&q))
            .cloned()
            .collect();
        sort.sort(&mut visible);
        self.visible = visible;
        self.visible_key = Some(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::categories::CategoryRule;
    use swoop_core::TaskStatus;

    fn task(id: u64, name: &str, status: TaskStatus) -> TaskSnapshot {
        TaskSnapshot {
            id: TaskId(id),
            url: format!("https://example.test/{name}"),
            file_name: name.into(),
            path: name.into(),
            total: Some(1),
            downloaded: 0,
            speed_bps: 0.0,
            status,
            resumable: true,
            segments: vec![],
            active_connections: 0,
            created_at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(id),
            completed_at: None,
            sha256: None,
        }
    }

    fn categories() -> Categories {
        Categories {
            enabled: true,
            rules: vec![
                CategoryRule {
                    name: "视频".into(),
                    extensions: "mp4".into(),
                    domains: String::new(),
                    directory: "Video".into(),
                },
                CategoryRule {
                    name: "压缩包".into(),
                    extensions: "zip".into(),
                    domains: String::new(),
                    directory: "Archives".into(),
                },
            ],
        }
    }

    fn refresh(
        cache: &mut ViewCache,
        tasks: &[TaskSnapshot],
        rules: &Categories,
        filter: Filter,
        category: Option<&str>,
    ) {
        cache.refresh_visible(tasks, rules, &[], filter, "", None, category, SortOrder::default());
    }

    #[test]
    fn counts_and_visible_list_follow_snapshot_and_filters() {
        let rules = categories();
        let mut tasks = vec![
            task(1, "a.mp4", TaskStatus::Completed),
            task(2, "b.zip", TaskStatus::Downloading),
            task(3, "c.bin", TaskStatus::Failed("x".into())),
        ];
        let mut cache = ViewCache::default();
        refresh(&mut cache, &tasks, &rules, Filter::All, None);
        assert_eq!(cache.visible().iter().map(|t| t.id.0).collect::<Vec<_>>(), [3, 2, 1], "默认按创建时间倒序");
        assert_eq!((cache.filter_count(Filter::Active), cache.filter_count(Filter::Failed)), (1, 1));
        assert_eq!((cache.category_count(0), cache.category_count(1)), (1, 1));
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("压缩包"));
        assert_eq!(cache.visible().iter().map(|t| t.id.0).collect::<Vec<_>>(), [2]);

        // 同一份快照：不重算
        tasks[1].file_name = "b.mp4".into();
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("压缩包"));
        assert_eq!(cache.visible().len(), 1);
        // 新快照：探测后改了文件名的任务重新分类
        cache.snapshot_changed();
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("压缩包"));
        assert!(cache.visible().is_empty());
        assert_eq!((cache.category_count(0), cache.category_count(1)), (2, 0));
        // 不存在的分类名不显示任何任务
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("已删除"));
        assert!(cache.visible().is_empty());
    }

    #[test]
    fn editing_rules_reclassifies_without_a_new_snapshot() {
        let mut rules = categories();
        let tasks = vec![task(1, "a.mp4", TaskStatus::Completed)];
        let mut cache = ViewCache::default();
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("视频"));
        assert_eq!(cache.visible().len(), 1);
        rules.rules[0].extensions = "mkv".into();
        refresh(&mut cache, &tasks, &rules, Filter::All, Some("视频"));
        assert!(cache.visible().is_empty());
        assert_eq!(cache.category_count(0), 0);
    }
}
