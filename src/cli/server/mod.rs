pub mod http_1;
pub mod http_2;
pub mod http_server;
pub mod server_config;

pub use http_server::Server;

use self::server_config::ServerConfig;

fn log_launch(sc: &ServerConfig) {
    let addr = sc.addr().to_string();
    tracing::info!(
        "\u{1F680} Gqlforge launched at [{}] over {}",
        addr,
        sc.http_version()
    );

    let gql_slug = sc.app_ctx.blueprint.server.routes.graphql();

    let graphiql_url = sc.graphiql_url() + gql_slug;
    // not a prefilled link, as that would log a URL with a query string
    tracing::info!(
        "\u{1F30D} Playground: https://gqlforge.pages.dev/playground/ (endpoint: {})",
        graphiql_url
    );
}
