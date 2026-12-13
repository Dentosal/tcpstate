# `tcpstate` - Sans-IO TCP socket library for Rust

This library provides a TCP state machine and data buffers. It is built to be integrated into a larger TCP/IP stack, and does not offer low-level functionality such as parsing TCP packets. It should be usable for BSD-style sockets.

This library supports `#[no_std]` as long as a global allocator is available (`alloc`). It uses flexible callback-based event handling, and avoids allocations whenever possible.

Socket calls behave like their POSIX counterparts: `recv` returns as soon as any data is available, and `Ok(0)` at end of stream. `shutdown` and `close` don't block; the connection is closed in the background. Closing with unread data, or receiving data after close, resets the connection. Retransmission gives up after 60 s without progress, failing pending calls with `TimedOut`.

### Not yet implemented

* Proper documentation for...
    * The pluggable `user_data` handler
        * Sequence number clock
    * Anything else
* User timeouts
* Send buffer size limit
* Accept new connections in TimeWait state as per RFC 1122 page 88
* Proper window scaling
* Nagle's Algorithm
* Proper congestion control (slow start threshold, fast recovery)
* `PSH` bit support
* Selective ACKs

### Support not planned

* `URG`ent pointer support

### State transition graph

![state transition graph](docs/images/state.svg)

(`RST` handling, `abort`, and the `Reset` state are omitted)

## Contributions

Welcome! Remember to run `cargo fmt` before committing and make sure that tests pass with `cargo test`.

## License

MIT
