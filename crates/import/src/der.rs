//! Just enough of a DER (ASN.1) reader for the structures NSS stores
//! Firefox's keys and passwords in.

pub const SEQUENCE: u8 = 0x30;
pub const OCTET_STRING: u8 = 0x04;
pub const INTEGER: u8 = 0x02;
pub const OID: u8 = 0x06;

/// One element: its tag and its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node<'a> {
    pub tag: u8,
    pub body: &'a [u8],
}

impl<'a> Node<'a> {
    /// Reads the single element that makes up `data`.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (node, rest) = read(data)?;
        rest.is_empty().then_some(node)
    }

    /// The elements inside a SEQUENCE.
    pub fn children(&self) -> Option<Vec<Node<'a>>> {
        if self.tag != SEQUENCE {
            return None;
        }
        let mut out = Vec::new();
        let mut rest = self.body;
        while !rest.is_empty() {
            let (node, next) = read(rest)?;
            out.push(node);
            rest = next;
        }
        Some(out)
    }

    pub fn octets(&self) -> Option<&'a [u8]> {
        (self.tag == OCTET_STRING).then_some(self.body)
    }

    pub fn oid(&self) -> Option<&'a [u8]> {
        (self.tag == OID).then_some(self.body)
    }

    pub fn integer(&self) -> Option<u64> {
        if self.tag != INTEGER || self.body.is_empty() || self.body.len() > 9 {
            return None;
        }
        let mut value: u64 = 0;
        for &byte in self.body {
            value = value.checked_shl(8)? | u64::from(byte);
        }
        Some(value)
    }
}

/// Reads one element from the front of `data`, returning it and the rest.
fn read(data: &[u8]) -> Option<(Node<'_>, &[u8])> {
    let (&tag, rest) = data.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut len = 0usize;
        for &byte in &rest[..count] {
            len = (len << 8) | usize::from(byte);
        }
        rest = &rest[count..];
        len
    };
    if rest.len() < len {
        return None;
    }
    Some((
        Node {
            tag,
            body: &rest[..len],
        },
        &rest[len..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_nested_sequences() {
        // SEQUENCE { OCTET STRING 01 02, INTEGER 300 }
        let data = [0x30, 0x08, 0x04, 0x02, 0x01, 0x02, 0x02, 0x02, 0x01, 0x2c];
        let node = Node::parse(&data).unwrap();
        let items = node.children().unwrap();
        assert_eq!(items[0].octets(), Some(&[1u8, 2][..]));
        assert_eq!(items[1].integer(), Some(300));
        assert!(Node::parse(&data[..5]).is_none());
    }

    #[test]
    fn reads_long_lengths() {
        let mut data = vec![0x04, 0x81, 200];
        data.extend(std::iter::repeat_n(7u8, 200));
        assert_eq!(Node::parse(&data).unwrap().octets().unwrap().len(), 200);
    }
}
