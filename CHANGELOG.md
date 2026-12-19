# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `FetchError::UnexpectedStatus` carries the status and body of a response
  that `get_parameter` cannot deserialize.
- `MdnsError::IpFamilyMismatch` and `MdnsError::InterfaceNotFound` report why
  `set_osc_ip` could not switch the advertised interface.

### Changed

- When `osc_ip` is `None`, `VRChatOsc::new` and `set_osc_ip` select the IPv4
  address of the OS default route instead of the first non-loopback address,
  which could belong to a VPN or virtual adapter. The route is probed by
  connecting a UDP socket, which sends nothing
  ([Winsock `connect`](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-connect)).
  The probe targets `8.8.8.8` rather than a TEST-NET-1 address, because
  [RFC 5737 §4](https://www.rfc-editor.org/rfc/rfc5737#section-4) asks
  operators to filter those blocks as non-routable.
- `set_osc_ip` joins the multicast group on the new interface before leaving
  the old one, re-announces registered services, and returns an error without
  changing any state when the switch fails.
- `HOST_INFO.OSC_IP` holds the advertised IP instead of `0.0.0.0`, since the
  [OSCQuery proposal](https://github.com/Vidvox/OSCQueryProposal#required-attributes)
  defines it as the address at which the OSC server can be reached.

### Fixed

- `fetch` sends the origin-form request target (`/path`) instead of an absolute
  URL, as [RFC 9112 §3.2.1](https://www.rfc-editor.org/rfc/rfc9112#section-3.2.1)
  requires for requests made directly to an origin server.
- `fetch` returns `UnexpectedStatus` for non-2xx responses instead of trying to
  parse the body as JSON. The
  [OSCQuery proposal](https://github.com/Vidvox/OSCQueryProposal#core-functionality)
  reports errors as HTTP status codes, and VRChat's
  [reference server](https://github.com/vrchat-community/vrc-oscquery-lib/blob/main/vrc-oscquery-lib/OSCQueryHttpServer.cs)
  answers unknown paths with a plain-text 404.
- `fetch` also returns `UnexpectedStatus` for 204 No Content, which OSCQuery
  uses for inappropriate queries and which carries no body
  ([RFC 9110 §15.3.5](https://www.rfc-editor.org/rfc/rfc9110#section-15.3.5)).
- mDNS responses carrying several services, or both A and AAAA records, are
  parsed per service instead of only the first record of each type.
  [RFC 6763 §12](https://www.rfc-editor.org/rfc/rfc6763#section-12) has
  responders include all address records, and
  [RFC 6762 §6.4](https://www.rfc-editor.org/rfc/rfc6762#section-6.4) has them
  aggregate answers into one message.
- mDNS goodbye packets (TTL 0) remove a discovered service one second later,
  and a fresh announcement within that second keeps it, as
  [RFC 6762 §10.1](https://www.rfc-editor.org/rfc/rfc6762#section-10.1)
  specifies.
- The OSC and mDNS receive loops no longer stop on `ConnectionReset`. On
  Windows a UDP socket reports it when an earlier send drew an ICMP Port
  Unreachable
  ([`recvfrom`](https://learn.microsoft.com/en-us/windows/win32/api/winsock/nf-winsock-recvfrom)),
  not a failure of the receiving socket.
- The local address for a given `osc_ip` is probed with destination port 80
  instead of 0, which BSD kernels reject with `EADDRNOTAVAIL`
  ([FreeBSD `in_pcb.c`](https://github.com/freebsd/freebsd-src/blob/main/sys/netinet/in_pcb.c)).

## [3.0.0] - 2026-11-15

### Added

- `Service` describes a discovered service by its instance name and address.
- `ServiceType` implements `Debug`, `Clone`, `PartialEq` and `Eq`.
- `OscRootNode` implements `Default`.
- `hickory_proto` is re-exported, so the types carried by `Error::HickoryError`
  and `MdnsError::MdnsProtoError` can be named without pinning a version.
- `rust-version = "1.88"`.

### Changed

- `VRChatOsc::new` returns `VRChatOsc` instead of `Arc<VRChatOsc>`. Wrap the
  handle in an `Arc` when the discovery callback needs to call back into it,
  and capture a `Weak` in the callback: the handle owns the callback, so an
  `Arc` captured there keeps the handle from ever being dropped.
- `ServiceType` carries a `Service` instead of a string holding the full mDNS
  name. Patterns passed to `send` and `get_parameter` are matched against the
  instance name; `send` still addresses only OSC services and `get_parameter`
  only OSCQuery services.
- `register` returns `Error::ServiceAlreadyRegistered` when the name, once
  sanitized for mDNS, is already registered on the handle.
- `unregister` and `shutdown` no longer return a `Result`.
- `send` returns the number of services the packet was addressed to.
- `get_parameter` returns one entry per matching service with the fetch result
  inside, and no longer wraps the collection in a `Result`.
- `OSCTransport` is now `OscTransport`, and its variants `Udp` and `Tcp`. The
  serialized names are unchanged.
- `OscNode::r#type` is now `OscNode::osc_type`. The serialized name is unchanged.
- `Error`, `ServiceType` and the module error enums are `#[non_exhaustive]`.
- `hickory-proto` is updated to 0.26, and tokio's `full` feature is replaced
  by `net`, `rt`, `sync` and `time`, by [@called-d](https://github.com/called-d)
  in [#16](https://github.com/minetake01/vrchat_osc/pull/16).

### Fixed

- `register` no longer leaves the OSC listener running when starting the
  OSCQuery server fails.
- Registering a name a second time no longer orphans the listener of the first
  registration.
- `find_non_loopback_ipv4` documentation no longer claims that link state is
  checked.
- The discovery notification task ends when the mDNS task drops the sender,
  instead of spinning on a closed channel. Reported and fixed by
  [@called-d](https://github.com/called-d) in
  [#17](https://github.com/minetake01/vrchat_osc/pull/17).
