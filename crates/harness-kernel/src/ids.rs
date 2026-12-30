/// A tool use's id, interned by the driver: equal ids are equal strings.
pub type CallId = u64;

/// Names one request to the kernel, and its one [`Reply`](crate::Effect::Reply). Each is greater
/// than every ticket before it.
pub type Ticket = u64;

/// A delivery's place among those the agent's inbox accepted, from 1.
pub type DeliveryId = u64;

pub(crate) fn has(list: &[u64], id: u64) -> bool {
    for x in list.iter() {
        if *x == id {
            return true;
        }
    }
    false
}

/// `list` but `id`, in order.
pub(crate) fn without(list: &[u64], id: u64) -> Vec<u64> {
    let mut kept = Vec::new();
    for x in list.iter() {
        if *x != id {
            kept.push(*x);
        }
    }
    kept
}
