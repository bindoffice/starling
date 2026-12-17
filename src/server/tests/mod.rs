use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName as TlsServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use super::*;
use crate::config::{ConfigLoader, LeastTimeConfig, LeastTimeMode, UpstreamMethod, compile};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn tls_client_builder(
    versions: &[&'static tokio_rustls::rustls::SupportedProtocolVersion],
) -> tokio_rustls::rustls::ConfigBuilder<ClientConfig, tokio_rustls::rustls::WantsVerifier> {
    ClientConfig::builder_with_provider(Arc::new(tls_crypto_provider(
        &crate::config::TlsCipherConfig::default(),
    )))
    .with_protocol_versions(versions)
    .unwrap()
}

fn tls_server_builder(
    versions: &[&'static tokio_rustls::rustls::SupportedProtocolVersion],
) -> tokio_rustls::rustls::ConfigBuilder<
    tokio_rustls::rustls::ServerConfig,
    tokio_rustls::rustls::WantsVerifier,
> {
    tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(tls_crypto_provider(
        &crate::config::TlsCipherConfig::default(),
    )))
    .with_protocol_versions(versions)
    .unwrap()
}

mod accel;
mod accel_buffering;
mod access;
mod access_log;
mod addition;
mod auth_delay;
mod auth_request_streaming;
mod auto_https;
mod autoindex;
mod basic;
mod browser;
mod charset;
mod client_abort;
mod connection_close;
mod dav;
mod disable_symlinks;
mod early_hints;
mod error_pages;
mod expires;
mod file_backed_body_cache_store;
mod flv;
mod gateway;
mod gateway_stores;
mod gunzip;
mod gzip_rules;
mod header_inheritance;
mod http_error_log;
mod image_filter;
mod keepalive_disable;
mod listener_options;
mod mail;
mod max_headers;
mod memcached;
mod memcached_timeouts;
mod mirror;
mod msie;
mod not_modified;
mod p0_streaming_failures;
mod post_action;
mod predicate_locations;
mod protocol_http2;
mod protocol_http3;
mod protocol_tls;
mod proxy;
mod proxy_cache;
mod proxy_cache_background;
mod proxy_cache_control;
mod proxy_cache_errors;
mod proxy_cache_index;
mod proxy_cache_loader;
mod proxy_cache_manager;
mod proxy_cache_methods;
mod proxy_cache_range;
mod proxy_cache_reload_streaming;
mod proxy_cache_revalidate;
mod proxy_cache_stale;
mod proxy_cache_stale_control;
mod proxy_cache_streaming;
mod proxy_cookie_flags;
mod proxy_grpc;
mod proxy_http2;
mod proxy_http2_keepalive;
mod proxy_store;
mod proxy_store_errors;
mod proxy_store_streaming;
mod proxy_timeouts;
mod ranges;
mod referer;
mod request_body;
mod request_body_unlimited;
mod request_headers;
mod response_headers;
mod response_transfer;
mod rewrite_filters;
mod script;
mod secure_link;
mod sent_headers;
mod server_tokens;
mod ssi;
mod static_files;
mod stream;
mod stream_bind;
mod stream_buffer;
mod stream_control;
mod stream_error_log;
mod stream_half_close;
mod stream_limits;
mod stream_pass;
mod stream_proxy_protocol;
mod stream_proxy_protocol_tls;
mod stream_proxy_ssl_alpn;
mod stream_proxy_ssl_name;
mod stream_proxy_ssl_server_name;
mod stream_rates;
mod stream_realip;
mod stream_retry;
mod stream_server_names;
mod stream_socket;
mod stream_ssl_alpn;
mod stream_ssl_preread;
mod stream_ssl_reject;
mod stream_ssl_timeout;
mod stream_tcp_nodelay;
mod stream_tls_main_inheritance;
mod stream_tls_sni;
mod stream_udp_limits;
mod stream_variables;
mod support;
mod tcp_nodelay;
mod trailers;
mod tunnel;
mod tunnel_cancellation;
mod tunnel_tls;
mod upstream_balancing;
mod upstream_buffering;
mod upstream_buffering_window;
mod upstream_keepalive;
mod upstream_ranges;
mod upstream_rates;
mod upstream_redirect;
mod upstream_socket;
mod upstream_trailers;
mod userid;
mod variable_compat;
mod wasm;
