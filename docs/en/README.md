# Cyberspace Mapping Scanner documentation

> **Experimental project** · APIs, configuration and data formats may change incompatibly. Back up data and test upgrades in an isolated environment.

This is the English entry point for the scanner component. The first translated pages cover deployment and language support. Advanced topics currently remain in Chinese and are linked explicitly below.

- [Deployment and verification](DEPLOYMENT.md)
- [Language selection and documentation maintenance](LOCALIZATION.md)
- [Complete Chinese documentation](https://docs.abdc.world/a/)
- [Change log (Chinese)](https://docs.abdc.world/a/CHANGELOG/)
- [Source repository](https://github.com/wshijiang/Network-Mapping-Scanner)

## Release preparation

This component is preparing **0.1.22**, paired with server **0.1.31**, scanner **0.1.22**, and web console **0.1.25**. Release PRs remain open for review; version tags have not been pushed. The paired server upgrades from 0.1.30 with idempotent incremental migrations and no ES projection rebuild; older installations must complete the transport endpoint migration first. Upgrade the Agent, Worker and complete module bundle together to IPC **3**, retaining node identity and pending results. See the [release and upgrade procedure (Chinese)](https://docs.abdc.world/s/RELEASING/) and the change log above for scope, rollback and tag checks after merging.

## Service detection engine upgrade

The scanner pins zgrab2 master snapshot `835aa53808aed88b4c3e017d623b374fb26dca95` (2026-10-22 UTC),
including upstream RDP support. The latest official release v1.0.0 does not contain RDP and is not
compatible with this scanner's RDP configuration. Upgrade the engine in native installations and
module bundles together with the Agent and Worker; container builds already pin the full revision.
RDP now collects negotiation, conditional TLS certificates and NTLM Challenge fingerprints without
submitting login credentials or opening a desktop session. Confirmed negotiation survives subsequent
TLS/NTLM errors, with the original status retained in `evidence[].status`. Certificate collection does
not establish trust. Large results retain compact negotiation/NTLM fields where possible.
See the [build, verification and usage guide (Chinese)](https://docs.abdc.world/a/USAGE/).
Native TCP and active UDP evidence retains NUL cleanup and `max_result_bytes` limits.

## Related components

- [Server documentation](https://docs.abdc.world/s/)
- [Web console documentation](https://docs.abdc.world/w/)
- [Scanner documentation](https://docs.abdc.world/a/)

The language menu switches to the translated counterpart when one exists. Otherwise it opens that language's documentation home. Translations do not change CLI options, API fields, protocol names or original evidence. Check the complete Chinese reference for features not covered here.
