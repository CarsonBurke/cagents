//! Notices that the computer is on another network.

use std::{
    collections::{BTreeSet, hash_map::DefaultHasher},
    ffi::CStr,
    hash::{Hash, Hasher},
    net::{Ipv4Addr, Ipv6Addr},
};

/// A number that changes when the computer joins or leaves a network, from
/// the addresses it has there. 0 without any.
pub fn network() -> u64 {
    let addresses = addresses();
    if addresses.is_empty() {
        return 0;
    }
    let mut hasher = DefaultHasher::new();
    addresses.hash(&mut hasher);
    hasher.finish()
}

fn addresses() -> BTreeSet<(Vec<u8>, Vec<u8>)> {
    let mut addresses = BTreeSet::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that freeifaddrs
    // releases, and each entry is read before that. An address is as large as
    // its family says.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return addresses;
        }
        let mut entry = list;
        while let Some(interface) = entry.as_ref() {
            entry = interface.ifa_next;
            let flags = interface.ifa_flags;
            if flags & libc::IFF_RUNNING as u32 == 0 || flags & libc::IFF_LOOPBACK as u32 != 0 {
                continue;
            }
            let Some(address) = interface.ifa_addr.as_ref() else {
                continue;
            };
            let bytes = match i32::from(address.sa_family) {
                libc::AF_INET => {
                    let address = &*interface.ifa_addr.cast::<libc::sockaddr_in>();
                    let address = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
                    // An address it gave itself, for want of a network.
                    if address.is_link_local() {
                        continue;
                    }
                    address.octets().to_vec()
                }
                libc::AF_INET6 => {
                    let address = &*interface.ifa_addr.cast::<libc::sockaddr_in6>();
                    let address = Ipv6Addr::from(address.sin6_addr.s6_addr);
                    if address.is_unicast_link_local() {
                        continue;
                    }
                    // The rest is changed every few hours on the same network.
                    address.octets()[..8].to_vec()
                }
                _ => continue,
            };
            let name = CStr::from_ptr(interface.ifa_name).to_bytes().to_vec();
            addresses.insert((name, bytes));
        }
        libc::freeifaddrs(list);
    }
    addresses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_network_has_the_same_number() {
        assert_eq!(network(), network());
        assert_eq!(network() == 0, addresses().is_empty());
    }
}
