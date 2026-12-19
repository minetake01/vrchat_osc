use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
};

use tokio::{net::UdpSocket, sync::RwLock};

use hickory_proto::{
    op::{Message, OpCode},
    rr::{
        rdata::{A, AAAA, PTR, SRV},
        Name, RData, Record,
    },
    serialize::binary::BinEncodable,
};

use crate::mdns::{MDNS_IPV4_ADDR, MDNS_IPV6_ADDR, MDNS_PORT};

/// TTL (Time to Live) for mDNS records in seconds.
const RECORD_TTL: u32 = 120;

/// Gets the interface index for a given IP address using if_addrs.
///
/// # Arguments
/// * `ip` - The IP address to look up.
/// * `if_addrs` - A slice of network interfaces to search.
///
/// # Returns
/// An `Option<u32>` containing the interface index if found.
pub fn get_interface_index(ip: &IpAddr, if_addrs: &[if_addrs::Interface]) -> Option<u32> {
    for iface in if_addrs {
        match (&iface.addr, ip) {
            (if_addrs::IfAddr::V4(v4), IpAddr::V4(target)) if v4.ip == *target => {
                return iface.index;
            }
            (if_addrs::IfAddr::V6(v6), IpAddr::V6(target)) if v6.ip == *target => {
                return iface.index;
            }
            _ => {}
        }
    }
    None
}

/// Sets up a multicast socket for mDNS matching the advertised IP family.
///
/// This function creates a UDP socket, configures it for address reuse,
/// binds it to the mDNS port on a wildcard address, and joins the
/// mDNS multicast group on the interface matching the advertised IP.
///
/// # Arguments
/// * `if_addrs` - A slice of network interfaces to join multicast groups on.
/// * `advertised_ip` - The IP address to advertise, used to determine IPv4 or IPv6.
///
/// # Returns
/// A `Result` containing an `Arc<AsyncPktInfoUdpSocket>` if successful.
pub async fn setup_multicast_socket(
    advertised_ip: IpAddr,
) -> Result<Arc<UdpSocket>, std::io::Error> {
    match advertised_ip {
        IpAddr::V4(ipv4) => {
            let socket = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            socket.set_reuse_address(true)?;
            #[cfg(target_family = "unix")]
            socket.set_reuse_port(true)?;
            socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
            socket.set_multicast_loop_v4(true)?;

            // Join multicast group on the advertised IP interface
            socket.join_multicast_v4(&MDNS_IPV4_ADDR, &ipv4)?;
            log::debug!("Joined mDNS IPv4 multicast group on interface {}", ipv4);

            // Set multicast interface to the advertised IP
            socket.set_multicast_if_v4(&ipv4)?;
            log::debug!("Set multicast IPv4 interface to {}", ipv4);

            socket.set_nonblocking(true)?;
            let socket = std::net::UdpSocket::from(socket);
            Ok(Arc::new(UdpSocket::from_std(socket)?))
        }
        IpAddr::V6(ipv6) => {
            let socket = socket2::Socket::new(
                socket2::Domain::IPV6,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            socket.set_reuse_address(true)?;
            #[cfg(target_family = "unix")]
            socket.set_reuse_port(true)?;
            socket.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, MDNS_PORT, 0, 0).into())?;
            socket.set_multicast_loop_v6(true)?;

            // Find the interface index for the advertised IPv6 address
            let if_addrs = if_addrs::get_if_addrs()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
            let if_index = get_interface_index(&advertised_ip, &if_addrs).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("No network interface found for IPv6 address {ipv6}"),
                )
            })?;
            socket.join_multicast_v6(&MDNS_IPV6_ADDR, if_index)?;
            log::debug!(
                "Joined mDNS IPv6 multicast group on interface {} with index {}",
                ipv6,
                if_index
            );

            // Set multicast interface to the interface index
            socket.set_multicast_if_v6(if_index)?;
            log::debug!("Set multicast IPv6 interface to index {}", if_index);

            socket.set_nonblocking(true)?;
            let socket = std::net::UdpSocket::from(socket);
            Ok(Arc::new(UdpSocket::from_std(socket)?))
        }
    }
}

/// Sends mDNS service announcement using only the specified advertised IP address.
///
/// This function creates an mDNS response message with the advertised IP address
/// and sends it via the appropriate multicast interface.
///
/// # Arguments
/// * `socket` - An `AsyncPktInfoUdpSocket` used for sending the data.
/// * `instance_name` - The fully qualified name of the service instance.
/// * `port` - The port number where the service is hosted.
/// * `advertised_ip` - The IP address to advertise (used in A/AAAA records).
///
/// # Returns
/// A `Result` containing the number of bytes sent, or an error if sending fails.
pub async fn send_mdns_announcement(
    socket: &UdpSocket,
    instance_name: &Name,
    port: u16,
    advertised_ip: &Arc<RwLock<IpAddr>>,
) -> Result<usize, hickory_proto::ProtoError> {
    let ip = *advertised_ip.read().await;
    let response_message = create_mdns_response_message(instance_name, ip, port);
    let bytes = response_message.to_bytes()?;

    // Determine multicast address based on IP family
    let multicast_addr: SocketAddr = match ip {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(MDNS_IPV4_ADDR), MDNS_PORT),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(MDNS_IPV6_ADDR), MDNS_PORT),
    };

    match socket.send_to(&bytes, multicast_addr).await {
        Ok(n) => {
            log::debug!(
                "Sent mDNS announcement for {} with IP {} ({} bytes)",
                instance_name,
                ip,
                n
            );
            Ok(n)
        }
        Err(e) => {
            log::warn!(
                "Failed to send mDNS announcement for {} with IP {}: {}",
                instance_name,
                ip,
                e
            );
            Ok(0)
        }
    }
}

/// Converts service instance information (name and socket address) into a specially formatted
/// mDNS response `Message`.
///
/// This function creates a specific packet structure.
/// The message includes:
/// - A PTR record in the Answer section: `service_type_name -> instance_name`
/// - SRV, A (for IPv4), or AAAA (for IPv6) records in the Additional section for the `instance_name`.
///
/// # Arguments
/// * `instance_name` - The fully qualified name of the service instance (e.g., `MyInstance._myservice._tcp.local.`).
/// * `interface_ip` - The `IpAddr` to be included in the A/AAAA records.
/// * `port` - The port number where the service instance is hosted.
///
/// # Returns
/// An mDNS `Message` configured as a response, ready to be serialized and sent.
pub fn create_mdns_response_message(
    instance_name: &Name,
    interface_ip: IpAddr,
    port: u16,
) -> Message {
    let mut message = Message::response(0, OpCode::Query);
    // Indicates this is an authoritative answer for the records
    message.metadata.authoritative = true;

    // --- PTR Record (Answer Section) ---
    // Points from the service type name to the service instance name.
    // e.g., _oscjson._tcp.local. PTR VRChat-Client-0000._oscjson._tcp.local.
    // The `instance_name.trim_to(3)` extracts the service type part.
    let service_type_name = instance_name.trim_to(3); // Assumes service type has 3 labels like _type._proto.local.
    message.add_answer(Record::from_rdata(
        service_type_name.clone(), // Owner: service type name
        RECORD_TTL,
        RData::PTR(PTR(instance_name.clone())), // RDATA: points to instance name
    ));

    // --- SRV Record (Additional Section) ---
    // Provides port and target host for the service instance.
    // e.g., VRChat-Client-0000._oscjson._tcp.local. SRV 0 0 9000 hostname.local.
    // The target in SRV should be the actual hostname providing the service.
    // Here, `instance_name` is used as the target.
    message.add_additional(Record::from_rdata(
        instance_name.clone(),
        RECORD_TTL,
        RData::SRV(SRV::new(0, 0, port, instance_name.clone())),
    ));

    // --- A or AAAA Record (Additional Section) ---
    // Provides the IP address for the target host specified in the SRV record (here, `instance_name`).
    match interface_ip {
        IpAddr::V4(ipv4_addr) => {
            message.add_additional(Record::from_rdata(
                instance_name.clone(),
                RECORD_TTL,
                RData::A(A(ipv4_addr)),
            ));
        }
        IpAddr::V6(ipv6_addr) => {
            message.add_additional(Record::from_rdata(
                instance_name.clone(),
                RECORD_TTL,
                RData::AAAA(AAAA(ipv6_addr)),
            ));
        }
    }
    message
}

/// A service record extracted from an incoming mDNS response message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractedService {
    /// Active service announcement with a non-zero TTL.
    Announcement { name: Name, addr: SocketAddr },
    /// Goodbye packet (RFC 6762 Section 10.1) indicating a service is shutting down (TTL == 0).
    Goodbye { name: Name },
}

/// Extracts all service announcements and goodbye notices from a received mDNS `Message`.
///
/// Correlates PTR -> SRV -> A/AAAA records by owner/target name so responses containing
/// multiple services or both A and AAAA records are handled accurately. Records with
/// `TTL == 0` are reported as [`ExtractedService::Goodbye`] per RFC 6762 Section 10.1.
pub fn extract_service_infos(message: &Message) -> Vec<ExtractedService> {
    let mut ptrs: Vec<(Name, u32)> = Vec::new();
    let mut srvs: Vec<(&Name, u16, &Name, u32)> = Vec::new();
    let mut addrs: Vec<(&Name, IpAddr, u32)> = Vec::new();

    for record in message.answers.iter().chain(message.additionals.iter()) {
        match &record.data {
            RData::PTR(ptr_data) => {
                ptrs.push((ptr_data.0.clone(), record.ttl));
            }
            RData::SRV(srv_data) => {
                srvs.push((&record.name, srv_data.port, &srv_data.target, record.ttl));
            }
            RData::A(a_data) => {
                addrs.push((&record.name, IpAddr::V4(a_data.0), record.ttl));
            }
            RData::AAAA(aaaa_data) => {
                addrs.push((&record.name, IpAddr::V6(aaaa_data.0), record.ttl));
            }
            _ => {}
        }
    }

    let mut results = Vec::new();
    for (instance_name, ptr_ttl) in ptrs {
        if ptr_ttl == 0 {
            results.push(ExtractedService::Goodbye {
                name: instance_name,
            });
            continue;
        }

        let Some(&(_, port, srv_target, srv_ttl)) = srvs
            .iter()
            .find(|(owner, _, _, _)| **owner == instance_name)
        else {
            continue;
        };

        if srv_ttl == 0 {
            results.push(ExtractedService::Goodbye {
                name: instance_name,
            });
            continue;
        }

        // Prefer an active IPv4 A record for the SRV target, falling back to an active AAAA record.
        let matching_addrs: Vec<(IpAddr, u32)> = addrs
            .iter()
            .filter(|(owner, _, _)| **owner == *srv_target)
            .map(|(_, ip, ttl)| (*ip, *ttl))
            .collect();

        if matching_addrs.is_empty() {
            continue;
        }

        let active_ip = matching_addrs
            .iter()
            .find(|(ip, ttl)| ip.is_ipv4() && *ttl > 0)
            .or_else(|| matching_addrs.iter().find(|(_, ttl)| *ttl > 0))
            .map(|(ip, _)| *ip);

        match active_ip {
            Some(ip) => results.push(ExtractedService::Announcement {
                name: instance_name,
                addr: SocketAddr::new(ip, port),
            }),
            None => results.push(ExtractedService::Goodbye {
                name: instance_name,
            }),
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::{
        op::{MessageType, ResponseCode},
        serialize::binary::BinDecodable,
    };

    const INSTANCE_NAME: &str = "test_service._osc._udp.local.";
    const PORT: u16 = 9000;

    fn instance_name() -> Name {
        Name::from_ascii(INSTANCE_NAME).unwrap()
    }

    fn announcement(ip: IpAddr) -> Message {
        create_mdns_response_message(&instance_name(), ip, PORT)
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn announcement_is_an_authoritative_response_with_ptr_in_answers() {
        // VRChat only registers a service when the PTR record sits in the
        // answer section; see WORKAROUNDS.md, issue 3.
        let message = announcement(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)));

        assert_eq!(message.metadata.id, 0);
        assert_eq!(message.metadata.message_type, MessageType::Response);
        assert_eq!(message.metadata.response_code, ResponseCode::NoError);
        assert!(message.metadata.authoritative);

        assert_eq!(message.answers.len(), 1);
        assert!(matches!(&message.answers[0].data, RData::PTR(_)));
        assert!(!message
            .additionals
            .iter()
            .any(|record| matches!(&record.data, RData::PTR(_))));
        assert!(message
            .additionals
            .iter()
            .any(|record| matches!(&record.data, RData::SRV(_))));
        assert!(message
            .additionals
            .iter()
            .any(|record| matches!(&record.data, RData::A(_))));
    }

    #[test]
    fn announcement_survives_the_wire_for_both_ip_families() {
        let ipv4 = Ipv4Addr::new(192, 168, 1, 10);
        let ipv6 = Ipv6Addr::LOCALHOST;

        for (ip, expected) in [
            (IpAddr::V4(ipv4), SocketAddr::from((ipv4, PORT))),
            (IpAddr::V6(ipv6), SocketAddr::from((ipv6, PORT))),
        ] {
            let bytes = announcement(ip).to_bytes().unwrap();
            let received = Message::from_bytes(&bytes).unwrap();

            assert_eq!(
                extract_service_infos(&received),
                vec![ExtractedService::Announcement {
                    name: instance_name(),
                    addr: expected,
                }]
            );
        }
    }

    #[test]
    fn extract_service_infos_handles_multiple_services_and_prefers_ipv4() {
        let osc_name = Name::from_ascii("VRChat-Client-1._osc._udp.local.").unwrap();
        let oscq_name = Name::from_ascii("VRChat-Client-1._oscjson._tcp.local.").unwrap();
        let host = Name::from_ascii("vrchat-host.local.").unwrap();

        let mut msg = Message::response(0, OpCode::Query);
        msg.add_answer(Record::from_rdata(
            Name::from_ascii("_osc._udp.local.").unwrap(),
            120,
            RData::PTR(PTR(osc_name.clone())),
        ));
        msg.add_answer(Record::from_rdata(
            Name::from_ascii("_oscjson._tcp.local.").unwrap(),
            120,
            RData::PTR(PTR(oscq_name.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            oscq_name.clone(),
            120,
            RData::SRV(SRV::new(0, 0, 50000, host.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            osc_name.clone(),
            120,
            RData::SRV(SRV::new(0, 0, 9000, host.clone())),
        ));
        // AAAA appears before A; IPv4 should still be preferred.
        msg.add_additional(Record::from_rdata(
            host.clone(),
            120,
            RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)),
        ));
        msg.add_additional(Record::from_rdata(
            host,
            120,
            RData::A(A(Ipv4Addr::new(192, 168, 1, 20))),
        ));

        let extracted = extract_service_infos(&msg);
        assert_eq!(
            extracted,
            vec![
                ExtractedService::Announcement {
                    name: osc_name,
                    addr: SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 9000)),
                },
                ExtractedService::Announcement {
                    name: oscq_name,
                    addr: SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 50000)),
                },
            ]
        );
    }

    #[test]
    fn extract_service_infos_recognizes_goodbye_packets() {
        let mut msg = Message::response(0, OpCode::Query);
        msg.add_answer(Record::from_rdata(
            Name::from_ascii("_osc._udp.local.").unwrap(),
            0,
            RData::PTR(PTR(instance_name())),
        ));

        assert_eq!(
            extract_service_infos(&msg),
            vec![ExtractedService::Goodbye {
                name: instance_name(),
            }]
        );
    }

    #[test]
    fn announcement_bytes_are_frozen() {
        // Peers read these packets record by record, so the encoding is part of
        // the contract with them. When this fails after a dependency bump,
        // confirm VRChat still registers the service before touching the
        // expectation.
        let bytes = announcement(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)))
            .to_bytes()
            .unwrap();

        assert_eq!(
            to_hex(&bytes),
            "000084000000000100000002045f6f7363045f756470056c6f63616c00000c000100000078000f0c\
             746573745f73657276696365c00cc027002100010000007800240000000023280c746573745f73\
             657276696365045f6f7363045f756470056c6f63616c00c02700010001000000780004c0a8010a"
        );
    }
}
