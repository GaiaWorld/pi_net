//! Concurrent MQTT filter index. A lookup returns owned values, never a read guard.
use parking_lot::RwLock;
use std::{collections::HashMap, fmt::Write, hash::Hash};
use zenoh_keyexpr::{keyexpr, keyexpr_tree::*};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct InvalidTopic;
impl std::fmt::Display for InvalidTopic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid topic or filter (maximum 128 levels)")
    }
}
impl std::error::Error for InvalidTopic {}
fn check(s: &str) -> Result<(), InvalidTopic> {
    if s.is_empty() || s.len() > 65535 || s.contains('\0') || s.split('/').count() > 128 {
        Err(InvalidTopic)
    } else {
        Ok(())
    }
}
pub fn validate_topic(s: &str) -> Result<(), InvalidTopic> {
    check(s)?;
    if s.contains(['+', '#']) {
        Err(InvalidTopic)
    } else {
        Ok(())
    }
}
pub fn validate_filter(s: &str) -> Result<(), InvalidTopic> {
    check(s)?;
    let mut levels = s.split('/').peekable();
    while let Some(l) = levels.next() {
        if l.contains(['+', '#']) && l != "+" && !(l == "#" && levels.peek().is_none()) {
            return Err(InvalidTopic);
        }
    }
    Ok(())
}
pub fn matches(filter: &str, topic: &str) -> bool {
    if validate_topic(topic).is_err()
        || validate_filter(filter).is_err()
        || topic.starts_with('$') && !filter.starts_with('$')
    {
        return false;
    }
    let mut levels = topic.split('/');
    for f in filter.split('/') {
        if f == "#" {
            return true;
        }
        let Some(l) = levels.next() else { return false };
        if f != "+" && f != l {
            return false;
        }
    }
    levels.next().is_none()
}
// The prefix separates system topics. Hex literals preserve empty levels and prevent
// values such as "*", "@..." or "$*" from acquiring key-expression semantics.
fn encode(s: &str) -> String {
    let mut key = if s.starts_with('$') { "s" } else { "n" }.to_owned();
    for l in s.split('/') {
        key.push('/');
        match l {
            "+" => key.push('*'),
            "#" => key.push_str("**"),
            _ => {
                key.push('v');
                for b in l.bytes() {
                    write!(key, "{b:02x}").unwrap()
                }
            }
        }
    }
    key
}
fn ke(s: &str) -> &keyexpr {
    keyexpr::new(s).expect("encoded MQTT levels")
}
pub struct TopicIndex<K: 'static, V: 'static>(RwLock<KeBoxTree<HashMap<K, V>>>);
impl<K: Eq + Hash + 'static, V: Clone + 'static> Default for TopicIndex<K, V> {
    fn default() -> Self {
        Self(RwLock::new(KeBoxTree::new()))
    }
}
impl<K: Eq + Hash + 'static, V: Clone + 'static> TopicIndex<K, V> {
    pub fn insert(&self, filter: &str, id: K, value: V) -> Result<Option<V>, InvalidTopic> {
        validate_filter(filter)?;
        let path = encode(filter);
        let mut tree = self.0.write();
        if let Some(map) = tree.node_mut(ke(&path)).and_then(|n| n.weight_mut()) {
            Ok(map.insert(id, value))
        } else {
            tree.insert(ke(&path), HashMap::from([(id, value)]));
            Ok(None)
        }
    }
    pub fn remove(&self, filter: &str, id: &K) -> Option<V> {
        validate_filter(filter).ok()?;
        let mut path = encode(filter);
        let mut tree = self.0.write();
        let map = tree.node_mut(ke(&path))?.weight_mut()?;
        let prior = map.remove(id)?;
        if map.is_empty() {
            tree.remove(ke(&path));
            while let Some(i) = path.rfind('/') {
                path.truncate(i);
                if !tree
                    .node(ke(&path))
                    .is_some_and(|n| n.weight().is_none() && n.children().is_empty())
                {
                    break;
                }
                tree.remove(ke(&path));
            }
        }
        Some(prior)
    }
    pub fn lookup(&self, topic: &str) -> Result<Vec<V>, InvalidTopic> {
        validate_topic(topic)?;
        let path = encode(topic);
        let tree = self.0.read();
        let mut levels = path.split('/');
        let Some(root) = tree.node(ke(levels.next().unwrap())) else {
            return Ok(vec![]);
        };
        let mut stack = vec![(root, levels)];
        let mut out = vec![];
        while let Some((node, mut it)) = stack.pop() {
            let children = node.children();
            if let Some(map) = children.child_at(ke("**")).and_then(|n| n.weight()) {
                out.extend(map.values().cloned())
            }
            if let Some(chunk) = it.next() {
                for k in [chunk, "*"] {
                    if let Some(n) = children.child_at(ke(k)) {
                        stack.push((n.as_ref(), it.clone()))
                    }
                }
            } else if let Some(map) = node.weight() {
                out.extend(map.values().cloned())
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matrix() {
        let parts = ["", "room", "$SYS", "a", "{id}", "@key", "*", "中文"];
        let mut filters = vec!["#".to_string()];
        let mut topics = vec![];
        for a in parts.into_iter().chain(["+"]) {
            for b in parts.into_iter().chain(["+"]) {
                for f in [
                    format!("{a}/{b}"),
                    format!("{a}/{b}/#"),
                    format!("{a}/{b}/+"),
                    format!("{a}/{b}/room"),
                ] {
                    filters.push(f)
                }
                if a != "+" && b != "+" {
                    topics.extend([
                        format!("{a}/{b}"),
                        format!("{a}/{b}/a"),
                        format!("{a}/{b}/room"),
                        format!("{a}/{b}//"),
                    ]);
                }
            }
            if !a.is_empty() {
                filters.push(a.to_string());
                filters.push(format!("{a}/#"));
                if a != "+" {
                    topics.push(a.to_string())
                }
            }
        }
        let tree = TopicIndex::default();
        for (i, f) in filters.iter().enumerate() {
            tree.insert(f, i, i).unwrap();
        }
        for topic in topics {
            let expected = filters
                .iter()
                .enumerate()
                .filter_map(|(i, f)| matches(f, &topic).then_some(i))
                .collect::<Vec<_>>();
            let mut actual = tree.lookup(&topic).unwrap();
            actual.sort();
            assert_eq!(actual, expected, "{topic}");
        }
        for (i, f) in filters.iter().enumerate() {
            assert_eq!(tree.remove(f, &i), Some(i))
        }
        assert!(tree.0.read().node(ke("n")).is_none());
    }
    #[test]
    fn concurrent_updates() {
        let tree = TopicIndex::default();
        for bad in ["", "a/#/b", "a+", "b#", "a\0"] {
            assert!(tree.insert(bad, 0, 0).is_err());
        }
        tree.insert("a/#", 0, 0).unwrap();
        std::thread::scope(|s| {
            for id in 1..=6 {
                let t = &tree;
                s.spawn(move || {
                    for _ in 0..500 {
                        t.insert("a/+", id, id).unwrap();
                        let result = t.lookup("a/").unwrap();
                        assert!(result.contains(&0) && result.contains(&id));
                        assert_eq!(t.remove("a/+", &id), Some(id));
                    }
                });
            }
        });
    }
}
