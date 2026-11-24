use super::*;

/// Each `.route(...)` call in `source`: where it starts, the path it registers, and the
/// methods its method router names.
fn registered_routes(source: &str) -> Vec<(usize, String, Vec<&'static str>)> {
    const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];
    let mut routes = Vec::new();
    for (at, _) in source.match_indices(".route(") {
        let mut depth = 0usize;
        let mut end = source.len();
        for (offset, character) in source[at + ".route".len()..].char_indices() {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = at + ".route".len() + offset;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &source[at..end];
        let path = call
            .split('"')
            .nth(1)
            .expect("a route names its path first")
            .to_string();
        let methods = METHODS
            .into_iter()
            .filter(|method| {
                call.match_indices(&format!("{method}(")).any(|(found, _)| {
                    call[..found].chars().next_back().is_some_and(|before| {
                        !before.is_alphanumeric() && before != '_' && before != ':'
                    })
                })
            })
            .collect();
        routes.push((at, path, methods));
    }
    routes
}

/// Every route whose method writes is registered under the layer that runs it to completion,
/// or is named in [`HELD_ON_THE_CONNECTION`], and every route named there is one that writes. A
/// route registered after the layer, or on a router it does not wrap, runs on its connection,
/// and the next client that hangs up on it cuts it wherever it stands.
#[test]
fn every_write_route_runs_under_the_write_layer_or_is_held_by_name() {
    let source = include_str!("../http.rs").replace("\r\n", "\n");
    let router = source
        .split("fn build_router(")
        .nth(1)
        .expect("the router this assertion is about")
        .split("\n}\n")
        .next()
        .expect("splitting always yields a first part");
    let layer = router
        .find("run_writes_to_completion")
        .expect("the router applies the write layer");
    let authentication = router
        .find("bearer_auth")
        .expect("the router applies authentication");
    assert!(
        layer < authentication,
        "the write layer must sit inside authentication, so a write runs with its principal"
    );

    let routes = registered_routes(router);
    assert!(
        routes.len() > 40,
        "the scan no longer finds the router's routes, so this assertion proves nothing"
    );
    let writes = |methods: &[&str]| {
        methods
            .iter()
            .any(|method| matches!(*method, "post" | "put" | "patch" | "delete"))
    };
    let mut problems = Vec::new();
    for (at, path, methods) in &routes {
        if writes(methods) && *at > layer {
            problems.push(format!(
                "{methods:?} {path} is registered outside the write layer"
            ));
        }
    }
    for (held_method, held_path) in HELD_ON_THE_CONNECTION {
        let method = held_method.to_ascii_lowercase();
        let named = writes(&[method.as_str()])
            && routes
                .iter()
                .any(|(_, path, methods)| path == held_path && methods.contains(&method.as_str()));
        if !named {
            problems.push(format!("{held_method} {held_path} names no write route"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
