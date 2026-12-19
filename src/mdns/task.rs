use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use hickory_proto::{
    op::{Message, MessageType, ResponseCode},
    rr::{Name, RecordType},
    serialize::binary::{BinDecodable, BinEncodable},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, RwLock},
    time::Instant,
};

use crate::mdns::{MDNS_IPV4_ADDR, MDNS_IPV6_ADDR, MDNS_PORT};

use super::utils::{create_mdns_response_message, extract_service_infos, ExtractedService};

/// Size of the buffer used for receiving UDP packets. 4KB is a common size.
const BUFFER_SIZE: usize = 4096;

/// Grace period before deleting a cache entry after an mDNS goodbye packet (RFC 6762 Section 10.1).
const GOODBYE_GRACE_PERIOD: Duration = Duration::from_secs(1);

/// Background Tokio task to handle incoming mDNS messages (queries and responses) on a single UDP socket.
///
/// This task continuously listens for mDNS packets on the provided `socket`.
/// When a packet is received, it's parsed into an mDNS `Message`.
/// - If it's a query, `handle_query` is called.
/// - If it's a response, `handle_response` is called.
///
/// # Arguments
/// * `socket` - An `Arc<AsyncPktInfoUdpSocket>` for mDNS communication. This socket should already be
///   configured for multicast.
/// * `notifier_tx` - An `mpsc::Sender` to notify about discovered services.
/// * `registered_services` - An `Arc<RwLock<...>>` providing access to services registered
///   by this mDNS instance. Used to respond to queries.
/// * `service_cache` - An `Arc<RwLock<...>>` for storing and updating information about
///   discovered services from responses.
/// * `follow_services` - An `Arc<RwLock<...>>` containing the set of service types this
///   instance is actively interested in.
/// * `advertised_ip` - The IP address to advertise in mDNS responses.
pub async fn server_task(
    socket: Arc<UdpSocket>,
    notifier_tx: mpsc::Sender<(Name, SocketAddr)>,
    registered_services: Arc<RwLock<HashMap<Name, HashMap<Name, u16>>>>,
    service_cache: Arc<RwLock<HashMap<Name, SocketAddr>>>,
    follow_services: Arc<RwLock<HashSet<Name>>>,
    advertised_ip: Arc<RwLock<IpAddr>>,
) {
    let mut buf = [0u8; BUFFER_SIZE]; // Initialize buffer
    let mut pending_goodbyes: HashMap<Name, Instant> = HashMap::new();

    loop {
        // Attempt to receive data from the UDP socket with sender address,
        // while expiring any pending RFC 6762 Section 10.1 goodbye entries on time.
        let recv_result = match pending_goodbyes.values().copied().min() {
            Some(next_deadline) => {
                match tokio::time::timeout_at(next_deadline, socket.recv_from(&mut buf)).await {
                    Ok(res) => Some(res),
                    Err(_) => None,
                }
            }
            None => Some(socket.recv_from(&mut buf).await),
        };

        let Some(recv_result) = recv_result else {
            expire_pending_goodbyes(&mut pending_goodbyes, &service_cache, Instant::now()).await;
            continue;
        };

        let (len, src_addr) = match recv_result {
            Ok(v) => v,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::ConnectionReset {
                    // On Windows, an ICMP Port Unreachable from a prior send_to (such as a
                    // unicast reply to a closed peer port) surfaces as WSAECONNRESET on the
                    // next recv_from. The socket remains usable, so keep receiving.
                    log::debug!(
                        "Ignoring UDP ConnectionReset on mDNS socket {:?}: {}",
                        socket.local_addr().ok(),
                        e
                    );
                    continue;
                } else if e.kind() == std::io::ErrorKind::BrokenPipe {
                    log::warn!(
                        "Socket connection error ({}). Task for {:?} might need to be restarted or interface is down.",
                        e,
                        socket.local_addr().ok()
                    );
                    break;
                } else {
                    log::error!(
                        "Failed to receive data on mDNS socket {:?}: {}",
                        socket.local_addr().ok(),
                        e
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };

        // If no data is received, continue the loop.
        if len == 0 {
            continue;
        }

        // Attempt to parse the received bytes into an mDNS message.
        let message = match Message::from_bytes(&buf[..len]) {
            Ok(msg) => msg,
            Err(e) => {
                log::warn!(
                    "Failed to parse mDNS message from bytes ({} bytes received) from {}: {}",
                    len,
                    src_addr,
                    e
                );
                continue;
            }
        };

        // Ignore messages with error response codes.
        if message.metadata.response_code != ResponseCode::NoError {
            log::debug!(
                "Ignoring mDNS message with response code: {:?}",
                message.metadata.response_code
            );
            continue;
        }

        // Process the message based on whether it's a query or a response.
        match message.metadata.message_type {
            MessageType::Query => {
                // Handle incoming mDNS queries.
                handle_query(
                    message,
                    &socket,
                    &registered_services,
                    &advertised_ip,
                    src_addr,
                )
                .await;
            }
            MessageType::Response => {
                // Handle incoming mDNS responses.
                handle_response(
                    message,
                    &notifier_tx,
                    &registered_services,
                    &service_cache,
                    &follow_services,
                    &mut pending_goodbyes,
                )
                .await;
            }
        }
    }
}

/// Handles an incoming mDNS query message.
///
/// It iterates through the questions in the query. If any question matches a service
/// registered by this mDNS instance, a response is formulated and sent back via the
/// provided `socket`.
///
/// # Arguments
/// * `query_message` - The parsed `Message` object representing the mDNS query.
/// * `socket` - The `AsyncPktInfoUdpSocket` to send responses from.
/// * `registered_services` - Read-only access to the map of locally registered services.
/// * `advertised_ip` - The IP address to use in response records.
/// * `pkt_info` - Packet information for unicast response handling.
async fn handle_query(
    query_message: Message,
    socket: &UdpSocket,
    registered_services: &Arc<RwLock<HashMap<Name, HashMap<Name, u16>>>>,
    advertised_ip: &Arc<RwLock<IpAddr>>,
    src_addr: SocketAddr,
) {
    // Use the configured advertised IP address for responses.
    let interface_ip = *advertised_ip.read().await;

    // Iterate over each query in the mDNS message.
    for query in &query_message.queries {
        log::trace!(
            "Received mDNS query for service name: {}, type: {:?}, class: {:?}",
            query.name(),
            query.query_type(),
            query.query_class()
        );

        // The query name could be a service type (e.g., "_http._tcp.local")
        // or a specific instance name (e.g., "MyWebServer._http._tcp.local").
        let query_name_str = query.name().to_utf8(); // For logging

        let services_guard = registered_services.read().await;

        // Case 1: Query is for a service type (e.g., PTR query for "_http._tcp.local.")
        // We should respond with PTR records for all instances of that service type.
        // The `query.name()` here is the service type.
        if query.query_type() == RecordType::PTR || query.query_type() == RecordType::ANY {
            // `query.name()` is the service type, e.g. `_oscjson._tcp.local.`
            if let Some(instances_map) = services_guard.get(query.name()) {
                for (instance_name, &port) in instances_map.iter() {
                    log::debug!(
                        "Responding to PTR/ANY query for service type {} with instance: {} at {}",
                        query_name_str,
                        instance_name,
                        port
                    );

                    let response_message =
                        create_mdns_response_message(instance_name, interface_ip, port);
                    let bytes = response_message.to_bytes();
                    match bytes {
                        Ok(bytes) => {
                            // mDNS unicast response handling
                            if query.mdns_unicast_response {
                                if let Err(e) = socket.send_to(&bytes, src_addr).await {
                                    log::error!(
                                        "Failed to send response for instance {}: {}",
                                        instance_name,
                                        e
                                    );
                                }
                            } else {
                                // Determine multicast address based on IP family
                                let multicast_addr: SocketAddr = match interface_ip {
                                    IpAddr::V4(_) => {
                                        SocketAddr::new(IpAddr::V4(MDNS_IPV4_ADDR), MDNS_PORT)
                                    }
                                    IpAddr::V6(_) => {
                                        SocketAddr::new(IpAddr::V6(MDNS_IPV6_ADDR), MDNS_PORT)
                                    }
                                };
                                if let Err(e) = socket.send_to(&bytes, multicast_addr).await {
                                    log::error!(
                                        "Failed to send multicast response for instance {}: {}",
                                        instance_name,
                                        e
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            log::error!(
                                "Failed to serialize response for instance {}: {}",
                                instance_name,
                                e
                            );
                        }
                    }
                }
            }
        }

        // Case 2: Query is for a specific service instance name (e.g., ANY/SRV/A query for "MyInstance._http._tcp.local.")
        // We need to find the service type part of the instance name to look up in `registered_services`.
        // The `query.name()` here is the instance name.
        // Example: query_name = "Instance.Type.Proto.Domain."
        // We need "Type.Proto.Domain." as the key for `services_guard`.
        if query.name().num_labels() > 3 {
            let service_type_key = query.name().trim_to(3); // e.g. _oscjson._tcp.local.

            if let Some(instances_map) = services_guard.get(&service_type_key) {
                // Now check if the specific instance `query.name()` is in this map.
                // Use get_key_value to retrieve the actual registered instance name (not the queried name).
                if let Some((registered_instance_name, &port)) =
                    instances_map.get_key_value(query.name())
                {
                    log::debug!(
                        "Responding to specific query for registered service instance: {} at {}",
                        registered_instance_name,
                        port
                    );

                    let response_message =
                        create_mdns_response_message(registered_instance_name, interface_ip, port);
                    let bytes = response_message.to_bytes();
                    match bytes {
                        Ok(bytes) => {
                            // mDNS unicast response handling
                            if query.mdns_unicast_response {
                                if let Err(e) = socket.send_to(&bytes, src_addr).await {
                                    log::error!(
                                        "Failed to send response for instance {}: {}",
                                        registered_instance_name,
                                        e
                                    );
                                }
                            } else {
                                // Determine multicast address based on IP family
                                let multicast_addr: SocketAddr = match interface_ip {
                                    IpAddr::V4(_) => {
                                        SocketAddr::new(IpAddr::V4(MDNS_IPV4_ADDR), MDNS_PORT)
                                    }
                                    IpAddr::V6(_) => {
                                        SocketAddr::new(IpAddr::V6(MDNS_IPV6_ADDR), MDNS_PORT)
                                    }
                                };
                                if let Err(e) = socket.send_to(&bytes, multicast_addr).await {
                                    log::error!(
                                        "Failed to send multicast response for instance {}: {}",
                                        registered_instance_name,
                                        e
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            log::error!(
                                "Failed to serialize response for instance {}: {}",
                                registered_instance_name,
                                e
                            );
                        }
                    }
                }
            }
        }
    }
}

async fn expire_pending_goodbyes(
    pending_goodbyes: &mut HashMap<Name, Instant>,
    service_cache: &Arc<RwLock<HashMap<Name, SocketAddr>>>,
    now: Instant,
) {
    let expired: Vec<Name> = pending_goodbyes
        .iter()
        .filter_map(|(name, &deadline)| (deadline <= now).then(|| name.clone()))
        .collect();

    if expired.is_empty() {
        return;
    }

    let mut cache_guard = service_cache.write().await;
    for name in expired {
        pending_goodbyes.remove(&name);
        if cache_guard.remove(&name).is_some() {
            log::debug!("Removed service from cache after mDNS goodbye grace period: {}", name);
        }
    }
}

/// Handles an incoming mDNS response message.
///
/// It extracts service information (instance name, address, port) from PTR, SRV,
/// and A/AAAA records in the response. If the service is one that this instance
/// is `follow`ing, the information is added to the `service_cache` and a
/// notification is sent via `notifier_tx`.
///
/// # Arguments
/// * `response_message` - The parsed `Message` object representing the mDNS response.
/// * `notifier_tx` - The sender channel to notify about newly discovered/updated services.
/// * `registered_services` - Read-only access to the map of locally registered services.
/// * `service_cache` - Writable access to the cache of discovered services.
/// * `follow_services` - Read-only access to the set of service types being followed.
/// * `pending_goodbyes` - Pending RFC 6762 Section 10.1 goodbye expirations.
async fn handle_response(
    response_message: Message,
    notifier_tx: &mpsc::Sender<(Name, SocketAddr)>,
    registered_services: &Arc<RwLock<HashMap<Name, HashMap<Name, u16>>>>,
    service_cache: &Arc<RwLock<HashMap<Name, SocketAddr>>>,
    follow_services: &Arc<RwLock<HashSet<Name>>>,
    pending_goodbyes: &mut HashMap<Name, Instant>,
) {
    let extracted = extract_service_infos(&response_message);
    if extracted.is_empty() {
        log::trace!("Response message did not contain complete service info or was not a service announcement.");
        return;
    }

    for entry in extracted {
        match entry {
            ExtractedService::Goodbye { name } => {
                // RFC 6762 Section 10.1: keep the record for 1 second so another responder
                // can rescue it before deletion.
                if service_cache.read().await.contains_key(&name) {
                    let deadline = Instant::now() + GOODBYE_GRACE_PERIOD;
                    pending_goodbyes.entry(name.clone()).or_insert(deadline);
                    log::debug!(
                        "Scheduled service removal after {:?} on mDNS goodbye: {}",
                        GOODBYE_GRACE_PERIOD,
                        name
                    );
                }
            }
            ExtractedService::Announcement {
                name: discovered_instance_name,
                addr: discovered_addr,
            } => {
                log::trace!(
                    "Potential service discovered in response: {} at {}",
                    discovered_instance_name,
                    discovered_addr
                );

                let service_type_name = discovered_instance_name.trim_to(3);

                let is_following: bool = {
                    let follow_guard = follow_services.read().await;
                    let registered_services_guard = registered_services.read().await;
                    follow_guard.contains(&service_type_name)
                        && !registered_services_guard
                            .get(&service_type_name)
                            .map_or(false, |instances| {
                                instances.contains_key(&discovered_instance_name)
                            })
                };

                if is_following {
                    if pending_goodbyes.remove(&discovered_instance_name).is_some() {
                        log::debug!(
                            "Cancelled pending mDNS goodbye on fresh announcement: {}",
                            discovered_instance_name
                        );
                    }
                    let mut cache_guard = service_cache.write().await;
                    let old_value =
                        cache_guard.insert(discovered_instance_name.clone(), discovered_addr);

                    if old_value.map_or(true, |old_addr| old_addr != discovered_addr) {
                        log::debug!(
                            "Service cache updated for: {} at {} (was {:?})",
                            discovered_instance_name,
                            discovered_addr,
                            old_value
                        );

                        if let Err(e) = notifier_tx
                            .send((discovered_instance_name.clone(), discovered_addr))
                            .await
                        {
                            log::error!(
                                "Failed to send notification for discovered service {}: {}",
                                discovered_instance_name,
                                e
                            );
                        }
                    } else {
                        log::trace!(
                            "Service cache already up-to-date for: {} at {}",
                            discovered_instance_name,
                            discovered_addr
                        );
                    }
                } else {
                    log::trace!(
                        "Ignoring discovered service {} of type {} because not followed.",
                        discovered_instance_name,
                        service_type_name
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::{
        rdata::{A, PTR, SRV},
        RData, Record,
    };
    use std::net::Ipv4Addr;

    fn goodbye_message(instance: &Name) -> Message {
        let mut msg = Message::response(0, hickory_proto::op::OpCode::Query);
        msg.add_answer(Record::from_rdata(
            instance.trim_to(3),
            0,
            RData::PTR(PTR(instance.clone())),
        ));
        msg
    }

    fn announcement_message(instance: &Name, addr: SocketAddr) -> Message {
        let host = Name::from_ascii("peer.local.").unwrap();
        let IpAddr::V4(ipv4) = addr.ip() else {
            unreachable!();
        };
        let mut msg = Message::response(0, hickory_proto::op::OpCode::Query);
        msg.add_answer(Record::from_rdata(
            instance.trim_to(3),
            120,
            RData::PTR(PTR(instance.clone())),
        ));
        msg.add_additional(Record::from_rdata(
            instance.clone(),
            120,
            RData::SRV(SRV::new(0, 0, addr.port(), host.clone())),
        ));
        msg.add_additional(Record::from_rdata(host, 120, RData::A(A(ipv4))));
        msg
    }

    #[tokio::test]
    async fn goodbye_waits_one_second_before_removing_from_cache() {
        let instance = Name::from_ascii("VRChat-Client-1._osc._udp.local.").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 9000));
        let (tx, _rx) = mpsc::channel(8);
        let registered = Arc::new(RwLock::new(HashMap::new()));
        let cache = Arc::new(RwLock::new(HashMap::from([(instance.clone(), addr)])));
        let follow = Arc::new(RwLock::new(HashSet::from([instance.trim_to(3)])));
        let mut pending = HashMap::new();

        handle_response(
            goodbye_message(&instance),
            &tx,
            &registered,
            &cache,
            &follow,
            &mut pending,
        )
        .await;

        // Still cached immediately after goodbye with a 1-second deadline.
        assert_eq!(cache.read().await.get(&instance), Some(&addr));
        let deadline = pending[&instance];

        // Still cached just before the 1-second grace period elapses.
        expire_pending_goodbyes(&mut pending, &cache, deadline - Duration::from_millis(1)).await;
        assert_eq!(cache.read().await.get(&instance), Some(&addr));

        // Removed once the 1-second grace period has elapsed.
        expire_pending_goodbyes(&mut pending, &cache, deadline).await;
        assert!(!cache.read().await.contains_key(&instance));
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn fresh_announcement_rescues_service_during_goodbye_grace_period() {
        let instance = Name::from_ascii("VRChat-Client-1._osc._udp.local.").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 20), 9000));
        let (tx, _rx) = mpsc::channel(8);
        let registered = Arc::new(RwLock::new(HashMap::new()));
        let cache = Arc::new(RwLock::new(HashMap::from([(instance.clone(), addr)])));
        let follow = Arc::new(RwLock::new(HashSet::from([instance.trim_to(3)])));
        let mut pending = HashMap::new();

        handle_response(
            goodbye_message(&instance),
            &tx,
            &registered,
            &cache,
            &follow,
            &mut pending,
        )
        .await;
        let deadline = pending[&instance];

        handle_response(
            announcement_message(&instance, addr),
            &tx,
            &registered,
            &cache,
            &follow,
            &mut pending,
        )
        .await;

        expire_pending_goodbyes(&mut pending, &cache, deadline + Duration::from_secs(1)).await;

        assert_eq!(cache.read().await.get(&instance), Some(&addr));
        assert!(pending.is_empty());
    }
}
