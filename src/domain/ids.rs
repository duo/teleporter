use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemotePeerId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteChatId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageMappingId(pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemotePartId(String);

impl RemotePartId {
    pub const PRIMARY: &'static str = "0";

    pub fn primary() -> Self {
        Self(Self::PRIMARY.to_owned())
    }

    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn from_index(index: usize) -> Self {
        Self(index.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn numeric_value(&self) -> Option<u64> {
        self.0.parse::<u64>().ok()
    }
}

impl Default for RemotePartId {
    fn default() -> Self {
        Self::primary()
    }
}

impl fmt::Display for RemotePartId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RemotePartId {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(value))
    }
}

impl PartialOrd for RemotePartId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RemotePartId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.numeric_value(), other.numeric_value()) {
            (Some(lhs), Some(rhs)) => lhs.cmp(&rhs).then_with(|| self.0.cmp(&other.0)),
            _ => self.0.cmp(&other.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RemotePartId;

    #[test]
    fn sorts_numeric_part_ids_by_number() {
        let mut ids = [
            RemotePartId::new("10"),
            RemotePartId::new("2"),
            RemotePartId::new("0"),
            RemotePartId::new("1"),
        ];

        ids.sort();

        assert_eq!(
            ids.iter().map(RemotePartId::as_str).collect::<Vec<_>>(),
            vec!["0", "1", "2", "10"]
        );
    }

    #[test]
    fn falls_back_to_lexical_order_for_non_numeric_ids() {
        let mut ids = [
            RemotePartId::new("b"),
            RemotePartId::new("a"),
            RemotePartId::new("10"),
            RemotePartId::new("2"),
        ];

        ids.sort();

        assert_eq!(
            ids.iter().map(RemotePartId::as_str).collect::<Vec<_>>(),
            vec!["2", "10", "a", "b"]
        );
    }
}
