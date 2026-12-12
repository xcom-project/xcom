# xcom-proto

The wire types and codec of the xcom frame protocol: the frames a home and a
worker exchange, and the file messages a worker sends back to read from home.

The protocol is specified in
[`docs/spec/`](https://github.com/xcom-project/xcom/tree/main/docs/spec) of the
xcom repository. The JSON vectors in `vectors/` and the conformance suites in
[`conformance/`](https://github.com/xcom-project/xcom/tree/main/conformance)
check an implementation against it. The `serde` feature derives `Serialize`
on `FileStats`.

MIT OR Apache-2.0, at your option.
