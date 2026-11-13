# Dashboard Integration Tests

## Overview

Comprehensive integration tests for the Dashboard Service that test all dashboard methods with real node instances, applications, actors, and clusters.

## Test File

- `suite/dashboard_integration_tests/` - Full integration tests for all dashboard methods, one module per concern:
  `summary_tests`, `nodes_tests`, `applications_tests`, `actors_tests`, `workflows_tests`,
  `tenant_scope_tests` (tenant isolation), `empty_node_tests`; shared fixtures in `support`
- `suite/dashboard_wasm_deployment_with_actors_tests.rs` - WASM deployment with actors
- `all_tests.rs` - the single test binary that includes `suite`

## Running Tests

```bash
# Run all integration tests (one binary, `all_tests`)
cargo test -p plexspaces-dashboard --test all_tests

# Run the dashboard integration modules only (name filter)
cargo test -p plexspaces-dashboard --test all_tests dashboard_integration_tests

# Run specific test
cargo test -p plexspaces-dashboard --test all_tests test_get_summary_with_single_node

# Run with output
cargo test -p plexspaces-dashboard --test all_tests -- --nocapture

# Run single-threaded (recommended to avoid port conflicts)
cargo test -p plexspaces-dashboard --test all_tests -- --test-threads=1
```

## Test Coverage

### Summary Tests
- ✅ `test_get_summary_with_single_node` - Basic summary with single node
- ✅ `test_get_summary_with_applications` - Summary with multiple applications
- ✅ `test_get_summary_comprehensive` - Comprehensive test with apps and actors

### Node Tests
- ✅ `test_get_nodes_single_node` - Get single node
- ✅ `test_get_nodes_with_pagination` - Pagination support

### Node Dashboard Tests
- ✅ `test_get_node_dashboard` - Full node dashboard with apps

### Application Tests
- ✅ `test_get_applications_empty` - Empty applications list
- ✅ `test_get_applications_with_multiple_apps` - Multiple applications
- ✅ `test_get_applications_with_name_pattern_filter` - Name pattern filtering
- ✅ `test_get_applications_pagination` - Pagination with many apps

### Actor Tests
- ✅ `test_get_actors_empty` - Empty actors list

### Workflow Tests
- ✅ `test_get_workflows` - Workflows list (may be empty if WorkflowService not registered)

### Dependency Health Tests
- ✅ `test_get_dependency_health` - Dependency health status

## Test Scenarios

### Simulated Scenarios

1. **Single Node**: Basic node with no applications or actors
2. **Multiple Applications**: Node with 3-15 registered applications
3. **Multiple Actors**: Node with actors of different types (calculator, processor, worker)
4. **Pagination**: Testing with page_size limits
5. **Filtering**: Name patterns, tenant IDs, cluster IDs
6. **Comprehensive**: Node with apps, actors, and all features enabled

### Test Helpers

- `create_test_node(node_id)` - Creates a test node with all services initialized
- `create_dashboard_service(node)` - Creates dashboard service from a node
- `register_application(node, name, version)` - Registers a mock application

### WASM Deployment Tests

`suite/dashboard_wasm_deployment_with_actors_tests.rs` has two tests, both
`#[ignore = "expensive full WASM deployment integration test; run explicitly"]`; run them with
`cargo test -p plexspaces-dashboard --test all_tests -- --ignored wasm_deployment_with`. Both
together finished in about 19 s in the last run. The `zip` dev-dependency builds the deploy
archive.

- The node is built with `with_auth_disabled()` on its own `TestDb`, listens on a port from
  `reserve_free_port()` (gRPC and HTTP share it) and is started with `Node::wait_ready`.
- A failed deploy or request fails the test; there is no skip path.
- `test_wasm_deployment_with_applicationspec_creates_actors` deploys an `ApplicationSpec` with
  two `test_wasm_actor` workers over gRPC and asserts `actors_by_type["test_wasm_actor"] == 2` on
  the home and node summaries, both workers in `GetActors`, and a clean `node.shutdown`.
- `test_dashboard_wasm_deployment_flow` builds an `app_file` zip (`app.wasm`, no config) in the
  test, deploys it over HTTP, then checks the dashboard application list, `actors_by_type`
  (`calculator_wasm`) and the node and home summaries.

## Validation

All tests validate:
- ✅ Correct response structure
- ✅ Expected counts (nodes, clusters, tenants, applications)
- ✅ Pagination metadata
- ✅ Filtering behavior
- ✅ Error handling

## Example Validation

The tests validate that:
- Empty nodes show at least 1 node, 1 cluster, 1 tenant
- Applications are correctly counted and filtered
- Pagination respects page_size
- Name pattern filtering works
- Node dashboard includes all expected sections

