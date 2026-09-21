//! Proxmox/Cozystack cluster topology: clusters, nodes, physical NICs, bonds, and the EVPN/SDN
//! zones layered on top — the first slice of "hosting/infra ops" ontology, picked because it is
//! the one gap this workspace can point at a real, dated incident for.
//!
//! ## Why this slice, and not DCIM/BGP/security/observability
//!
//! A survey across opsfold, netverify/netfold, and CreatureGRC (see
//! `bedrock/docs/sangdb-infra-ontology-survey.md` for the full writeup) found:
//!
//! - **Racks and rack elevations already exist** — `opsfold::netops::dcim::Rack`/`DeviceMount`
//!   (`opsfold/src/netops.rs:292,357`), served at the real NetBox-compatible `/api/dcim/*` paths.
//!   Re-modelling them here would be a parallel schema, the exact thing this survey was told not
//!   to build.
//! - **BGP sessions already exist** — `opsfold::netops::BgpSession`
//!   (`opsfold/src/netops.rs:49-61`; NOT `opsfold/src/bgp.rs` as RFC 0008 §4.8 states — that file
//!   does not exist, the type lives in `netops.rs`, corrected in the survey doc). This module
//!   references a BGP session by its opsfold id rather than redefining it.
//! - **Interface/VLAN/bond/routing config already has a real vendor-neutral IR** —
//!   `netfold::NetworkModel` (`fold/netfold/src/lib.rs:524`, mirroring netverify's
//!   `nv_ir::model::NetworkModel`) already models `Interface`, `Bond`, `BondMode`, `VlanIface`,
//!   `BgpConfig`, `FirewallModel`, etc., and opsfold's `vymanager` already formats it for VyOS.
//!   Bedrock does not depend on `netfold` or `nv-core` today (the `nv-*` path deps are parked in
//!   `bedrock/Cargo.toml` — the sibling checkout they pointed at does not exist), so this module
//!   cannot import those types; where a concept already has a `netfold`/`nv-ir` shape (bond mode)
//!   this module mirrors its vocabulary instead of inventing a new one, and documents the mirror.
//! - **No Proxmox cluster/node/VM topology exists anywhere.** Confirmed by direct search: no
//!   `Cluster`, `Node`, `Vm`, `Proxmox`, or `Hypervisor` struct exists in opsfold. Proxmox
//!   guests are flattened into generic `PlatformEntity` rows (`id = 100000 + vmid`,
//!   `opsfold/src/collect/pve.rs:7`) with no cluster/node grouping, no hardware attributes, and
//!   no EVPN/SDN zone modelling. This is the real gap.
//! - **The gap has a real, dated shape to design against**: `docs/fmea/edge-network.md` and
//!   `docs/rfcs/0023-edge-network-pilot.md` (infrastructure repository) document two live Proxmox
//!   clusters (`cluster-a`, `cluster-b`), a hardware asymmetry between them (`cluster-a`: one 1GbE NIC,
//!   not bonded; `cluster-b`: two 2.5GbE NICs, LACP-bonded `bond0`) that FM-TCZ-01/FM-TCZ-05
//!   name as a real failure mode (a single NIC failure or a large LINSTOR/DRBD resync on `cluster-a`
//!   can sever or starve both control-plane and storage traffic at once, because they share the
//!   one physical link), and a working EVPN pilot (controller `edge-ctrl-1`, ASN 64512, zone
//!   `zone-a`, VLAN/VNI 104, vnet `vnet104`, subnet `zone-a-192.0.2.104-24`). None of that is data
//!   anywhere today — it is prose. This module is the schema that would let it become rows.
//!
//! Security/GRC and observability are deliberately **not** touched here: opsfold's
//! `ontologist.rs` already reflects twelve CreatureGRC tables plus `grc_findings -> event` into
//! its own store, and duplicating that reflection by hand in bedrock would be the same mistake as
//! re-modelling DCIM. See the survey doc for what a future security/observability slice would
//! need to add instead of duplicate.
//!
//! ## Cross-references are soft, by convention, not live foreign keys
//!
//! `platform_entity_ref` / `bgp_session_ref` style properties below carry another system's id as
//! plain text (matching the id convention that system already uses — e.g. opsfold's
//! `100000 + vmid` for Proxmox guests). Bedrock's `OntologyStore` and opsfold's `ontologist.rs`
//! are two different stores today (see the survey doc); a `LinkType` cannot span them safely
//! until both land in the same store, so the join is documented and enforced by convention, not
//! by an integrity constraint. Do not read a `_ref` field as validated.

use crate::ontology::*;

fn value_type(id: &str, name: &str, base: FieldType) -> ValueType {
    ValueType {
        value_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        base_type: base,
        constraints: Vec::new(),
    }
}

fn prop(id: &str, name: &str, vt: ValueType, required: bool, description: &str) -> PropertyType {
    PropertyType {
        property_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        value_type: vt,
        required,
        primary_key: name == "id",
        shared: false,
    }
}

fn ot(
    id: &str,
    name: &str,
    description: &str,
    props: Vec<PropertyType>,
    links: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        space_id: "infra".to_string(),
        extends: None,
        property_types: props,
        link_type_ids: links.iter().map(|s| s.to_string()).collect(),
        action_type_ids: Vec::new(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
    }
}

fn link(id: &str, name: &str, from: &str, to: &str, card: Cardinality) -> LinkType {
    LinkType {
        link_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        from_object_type_id: from.to_string(),
        to_object_type_id: to.to_string(),
        cardinality: card,
        specializes: None,
    }
}

/// The infra ontology: Proxmox cluster/node/VM topology, physical NIC/bond hardware, and the
/// EVPN/SDN zones layered on top. Grounded in the `cluster-a`/`cluster-b` pilot
/// (`docs/fmea/edge-network.md`, `docs/rfcs/0023-edge-network-pilot.md` in the
/// infrastructure repository) rather than authored speculatively.
pub fn infra_ontology() -> Ontology {
    let text = || value_type("infra.vt.text", "Text", FieldType::String);
    let number = || value_type("infra.vt.number", "Number", FieldType::Number);
    let boolean = || value_type("infra.vt.boolean", "Boolean", FieldType::Boolean);
    // Mirrors `netfold::BondMode` / `nv_ir::model::BondMode` (`fold/netfold/src/lib.rs:592`,
    // `nv-ir/src/model.rs:66`) exactly, so a value read from a parsed VyOS/Proxmox bond config
    // needs no translation to land in this field.
    let bond_mode = || {
        value_type(
            "infra.vt.bond_mode",
            "Bond mode",
            FieldType::Enum(vec![
                "lacp".into(),
                "active_backup".into(),
                "round_robin".into(),
                "xor".into(),
                "unknown".into(),
            ]),
        )
    };
    let vm_status = || {
        value_type(
            "infra.vt.vm_status",
            "VM/CT status",
            FieldType::Enum(vec![
                "running".into(),
                "stopped".into(),
                "paused".into(),
                "unknown".into(),
            ]),
        )
    };

    let cluster = ot(
        "infra.proxmox_cluster",
        "Proxmox cluster",
        "A Proxmox VE cluster (corosync quorum group). E.g. `cluster-a`, `cluster-b` — both \
         `expected_votes = 2` with no qdevice per FM-TCZ-03 in edge-network.md, which is \
         exactly the split-brain risk this field set exists to make queryable.",
        vec![
            prop("infra.proxmox_cluster.id", "id", text(), true, "Cluster name, e.g. \"cluster-a\"."),
            prop("infra.proxmox_cluster.expected_votes", "expected_votes", number(), false, "Corosync expected_votes. 2 with no qdevice is a real split-brain exposure, not a default to ignore."),
            prop("infra.proxmox_cluster.has_qdevice", "has_qdevice", boolean(), false, "Whether a QDevice/QNetd tiebreaker is configured."),
            prop("infra.proxmox_cluster.notes", "notes", text(), false, ""),
        ],
        &["infra.lt.node_cluster", "infra.lt.zone_cluster"],
    );

    let node = ot(
        "infra.proxmox_node",
        "Proxmox node",
        "One hypervisor host in a Proxmox cluster. E.g. `node-a1`/`node-a3` (cluster-a).",
        vec![
            prop("infra.proxmox_node.id", "id", text(), true, "Node hostname, unique within the cluster."),
            prop("infra.proxmox_node.cluster_id", "cluster_id", text(), true, "The `infra.proxmox_cluster.id` this node belongs to (also carried as the `infra.lt.node_cluster` link)."),
            prop("infra.proxmox_node.management_addr", "management_addr", text(), false, "Management-plane IP/hostname."),
            prop("infra.proxmox_node.platform_entity_ref", "platform_entity_ref", text(), false, "Soft cross-reference to the opsfold `PlatformEntity.id` for this node, where one exists. Not a validated foreign key — see module doc."),
        ],
        &["infra.lt.node_cluster", "infra.lt.interface_node", "infra.lt.bond_node", "infra.lt.vm_node"],
    );

    let interface = ot(
        "infra.network_interface",
        "Physical network interface",
        "A physical NIC on a node, at hardware-inventory granularity (count/speed), one level \
         below `netfold::Interface`'s config-level view of the same port. E.g. cluster-a's `eno2`: \
         a single 1GbE NIC, not bonded — the exact asymmetry FM-TCZ-01/FM-TCZ-05 name as a real \
         failure mode against cluster-b's bonded 2x2.5GbE pair.",
        vec![
            prop("infra.network_interface.id", "id", text(), true, "`<node_id>/<name>`, e.g. \"cluster-a-node-a1/eno2\"."),
            prop("infra.network_interface.node_id", "node_id", text(), true, "The `infra.proxmox_node.id` this NIC is fitted to."),
            prop("infra.network_interface.name", "name", text(), true, "OS interface name, e.g. \"eno2\". Matches `netfold::Interface.name` when a parsed config exists for the same port."),
            prop("infra.network_interface.speed_gbps", "speed_gbps", number(), false, "Link speed in Gbps, e.g. 1, 2.5, 10."),
        ],
        &["infra.lt.interface_node", "infra.lt.interface_bond"],
    );

    let bond = ot(
        "infra.bond",
        "Network bond",
        "A Linux bond aggregating one or more physical interfaces on a node, e.g. cluster-b's \
         `bond0` (2x2.5GbE, LACP). Mirrors `netfold::Bond`'s shape; member interfaces are the \
         `infra.lt.interface_bond` link rather than a duplicated member list, so there is one \
         place membership lives.",
        vec![
            prop(
                "infra.bond.id",
                "id",
                text(),
                true,
                "`<node_id>/<name>`, e.g. \"cluster-b-node-b1/bond0\".",
            ),
            prop(
                "infra.bond.node_id",
                "node_id",
                text(),
                true,
                "The `infra.proxmox_node.id` this bond exists on.",
            ),
            prop(
                "infra.bond.name",
                "name",
                text(),
                true,
                "OS bond name, e.g. \"bond0\".",
            ),
            prop(
                "infra.bond.mode",
                "mode",
                bond_mode(),
                false,
                "Bonding mode.",
            ),
        ],
        &["infra.lt.bond_node", "infra.lt.interface_bond"],
    );

    let vm = ot(
        "infra.vm",
        "Proxmox VM/CT",
        "A Proxmox VM or LXC container. opsfold already tracks the guest itself as a \
         `PlatformEntity` (`id = 100000 + vmid`, `opsfold/src/collect/pve.rs:7`); this object \
         type adds the topology view (which node, which SDN vnet) that `PlatformEntity`'s five \
         fixed scalars have no room for. E.g. `vm-a1` (vmid 100) per RFC 0023 §4.",
        vec![
            prop("infra.vm.id", "id", text(), true, "`<node_id>/<vmid>`, e.g. \"cluster-a-node-a1/100\"."),
            prop("infra.vm.vmid", "vmid", number(), true, "Proxmox VMID."),
            prop("infra.vm.name", "name", text(), false, "e.g. \"vm-a1\"."),
            prop("infra.vm.node_id", "node_id", text(), true, "Current host `infra.proxmox_node.id`."),
            prop("infra.vm.status", "status", vm_status(), false, ""),
            prop("infra.vm.platform_entity_ref", "platform_entity_ref", text(), false, "Soft cross-reference to the opsfold `PlatformEntity.id` (`100000 + vmid`) for this guest. Not a validated foreign key — see module doc."),
        ],
        &["infra.lt.vm_node", "infra.lt.vm_vnet"],
    );

    // ── EVPN/SDN — the Proxmox SDN layer on top of the cluster, per RFC 0023 §4.6/§11.3 and the
    // `zone-a` pilot's applied config (controller/zone/vnet/subnet, in that containment order).
    let evpn_controller = ot(
        "infra.evpn_controller",
        "EVPN controller",
        "A Proxmox SDN EVPN controller — the BGP-speaking control plane for one or more zones. \
         E.g. `edge-ctrl-1`, ASN 64512, peer `192.0.2.103` (RFC 0023 lines 227-248). Distinct \
         from `opsfold::netops::BgpSession`: a controller is a Proxmox SDN object that may be \
         backed by one or more underlying BGP sessions, not a 1:1 wrapper around one.",
        vec![
            prop("infra.evpn_controller.id", "id", text(), true, "Controller name, e.g. \"edge-ctrl-1\"."),
            prop("infra.evpn_controller.asn", "asn", number(), true, "Local ASN, e.g. 64512."),
            prop("infra.evpn_controller.peer_address", "peer_address", text(), false, "BGP peer address, e.g. \"192.0.2.103\"."),
            prop("infra.evpn_controller.bgp_session_ref", "bgp_session_ref", text(), false, "Soft cross-reference to the opsfold `BgpSession.id` for this peering, where one exists. Not a validated foreign key — see module doc."),
        ],
        &["infra.lt.zone_controller"],
    );

    let evpn_zone = ot(
        "infra.evpn_zone",
        "EVPN zone",
        "A Proxmox SDN EVPN zone, scoped to specific cluster nodes. E.g. zone `zone-a`, \
         vrf-vxlan tag 104, nodes `node-a1,node-a3` (RFC 0023 lines 227-248). Node scoping is \
         the `infra.lt.zone_node` link, not an embedded list.",
        vec![
            prop("infra.evpn_zone.id", "id", text(), true, "Zone name, e.g. \"zone-a\"."),
            prop("infra.evpn_zone.controller_id", "controller_id", text(), true, "The `infra.evpn_controller.id` this zone is controlled by."),
            prop("infra.evpn_zone.vrf_vxlan_tag", "vrf_vxlan_tag", number(), false, "The VRF-VXLAN tag, e.g. 104. Also the VLAN id in the non-EVPN path — RFC 0023 §11.3 notes the VNI (24-bit) vs VLAN (12-bit, 4094 max) distinction explicitly; this field holds whichever tag the zone was configured with."),
        ],
        &["infra.lt.zone_controller", "infra.lt.zone_cluster", "infra.lt.zone_node"],
    );

    let evpn_vnet = ot(
        "infra.evpn_vnet",
        "EVPN vnet",
        "A Proxmox SDN vnet within a zone. E.g. `vnet104`, tag 104 (RFC 0023 lines 227-248).",
        vec![
            prop(
                "infra.evpn_vnet.id",
                "id",
                text(),
                true,
                "Vnet name, e.g. \"vnet104\".",
            ),
            prop(
                "infra.evpn_vnet.zone_id",
                "zone_id",
                text(),
                true,
                "The `infra.evpn_zone.id` this vnet belongs to.",
            ),
            prop(
                "infra.evpn_vnet.vlan_tag",
                "vlan_tag",
                number(),
                false,
                "e.g. 104.",
            ),
        ],
        &["infra.lt.vnet_zone", "infra.lt.vm_vnet"],
    );

    let evpn_subnet = ot(
        "infra.evpn_subnet",
        "EVPN subnet",
        "The IPv4 subnet bound to an EVPN vnet. E.g. `zone-a-192.0.2.104-24`, gateway \
         `192.0.2.104` (RFC 0023 lines 227-248).",
        vec![
            prop(
                "infra.evpn_subnet.id",
                "id",
                text(),
                true,
                "Subnet name, e.g. \"zone-a-192.0.2.104-24\".",
            ),
            prop(
                "infra.evpn_subnet.vnet_id",
                "vnet_id",
                text(),
                true,
                "The `infra.evpn_vnet.id` this subnet is bound to.",
            ),
            prop(
                "infra.evpn_subnet.cidr",
                "cidr",
                text(),
                true,
                "e.g. \"192.0.2.104/24\".",
            ),
            prop(
                "infra.evpn_subnet.gateway",
                "gateway",
                text(),
                false,
                "e.g. \"192.0.2.104\".",
            ),
        ],
        &["infra.lt.subnet_vnet"],
    );

    let link_types = vec![
        link(
            "infra.lt.node_cluster",
            "member_of",
            "infra.proxmox_node",
            "infra.proxmox_cluster",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.interface_node",
            "attached_to",
            "infra.network_interface",
            "infra.proxmox_node",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.bond_node",
            "exists_on",
            "infra.bond",
            "infra.proxmox_node",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.interface_bond",
            "bonded_into",
            "infra.network_interface",
            "infra.bond",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.vm_node",
            "hosted_on",
            "infra.vm",
            "infra.proxmox_node",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.zone_controller",
            "controlled_by",
            "infra.evpn_zone",
            "infra.evpn_controller",
            Cardinality::ManyToOne,
        ),
        // A zone scopes to specific nodes (RFC 0023's `nodes` field), which in practice is a
        // subset of one cluster's nodes — hence both the direct zone->cluster link (which
        // cluster hosts this zone at all) and the zone->node link (exactly which nodes).
        link(
            "infra.lt.zone_cluster",
            "scoped_to_cluster",
            "infra.evpn_zone",
            "infra.proxmox_cluster",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.zone_node",
            "scoped_to_node",
            "infra.evpn_zone",
            "infra.proxmox_node",
            Cardinality::ManyToMany,
        ),
        link(
            "infra.lt.vnet_zone",
            "belongs_to",
            "infra.evpn_vnet",
            "infra.evpn_zone",
            Cardinality::ManyToOne,
        ),
        link(
            "infra.lt.subnet_vnet",
            "belongs_to",
            "infra.evpn_subnet",
            "infra.evpn_vnet",
            Cardinality::ManyToOne,
        ),
        // A VM's primary NIC rides one SDN vnet (RFC 0023 §4.5's VM -> pilot-VLAN-IP mapping).
        link(
            "infra.lt.vm_vnet",
            "attached_to",
            "infra.vm",
            "infra.evpn_vnet",
            Cardinality::ManyToOne,
        ),
    ];

    Ontology {
        ontology_id: "infra".into(),
        name: "Infra".into(),
        description: "Proxmox cluster/node/VM topology, physical NIC/bond hardware, and the \
                       EVPN/SDN zones layered on top — grounded in the cluster-a/cluster-b pilot \
                       (edge-network.md, RFC 0023). Deliberately does not re-model DCIM \
                       racks (opsfold::netops::dcim), BGP sessions (opsfold::netops::BgpSession), \
                       or interface/routing config (netfold::NetworkModel) — see this module's \
                       doc comment."
            .into(),
        spaces: vec![Space {
            space_id: "infra".into(),
            name: "Infra".into(),
            description:
                "Hosting/infrastructure topology: Proxmox clusters, nodes, hardware, and SDN."
                    .into(),
            created_at: String::new(),
        }],
        object_types: vec![
            cluster,
            node,
            interface,
            bond,
            vm,
            evpn_controller,
            evpn_zone,
            evpn_vnet,
            evpn_subnet,
        ],
        value_types: vec![text(), number(), boolean(), bond_mode(), vm_status()],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::infra_ontology;
    use crate::ontology::OntologyStore;

    #[test]
    fn the_infra_ontology_loads_into_the_store_as_rows() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&infra_ontology());
        for id in [
            "infra.proxmox_cluster",
            "infra.proxmox_node",
            "infra.network_interface",
            "infra.bond",
            "infra.vm",
            "infra.evpn_controller",
            "infra.evpn_zone",
            "infra.evpn_vnet",
            "infra.evpn_subnet",
        ] {
            assert!(
                store
                    .get_row::<bedrock::ontology::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
        assert!(
            !store.search_by_token("object_type", "Proxmox").is_empty(),
            "indexed by name"
        );
    }

    #[test]
    fn every_link_an_object_names_actually_exists() {
        let ont = infra_ontology();
        for ot in &ont.object_types {
            for l in &ot.link_type_ids {
                assert!(
                    ont.link_types.iter().any(|lt| &lt.link_type_id == l),
                    "{} names missing link {l}",
                    ot.name
                );
            }
        }
    }

    #[test]
    fn every_link_endpoint_is_a_real_object_type_in_this_ontology() {
        let ont = infra_ontology();
        for lt in &ont.link_types {
            assert!(
                ont.object_types
                    .iter()
                    .any(|o| o.object_type_id == lt.from_object_type_id),
                "{}: from-type {} is not defined here",
                lt.link_type_id,
                lt.from_object_type_id
            );
            assert!(
                ont.object_types
                    .iter()
                    .any(|o| o.object_type_id == lt.to_object_type_id),
                "{}: to-type {} is not defined here",
                lt.link_type_id,
                lt.to_object_type_id
            );
        }
    }

    /// The concrete asymmetry FM-TCZ-01/FM-TCZ-05 name: `cluster-a` has one unbonded 1GbE NIC per
    /// node, `cluster-b` has a bonded 2x2.5GbE pair. If this schema cannot represent that
    /// difference, it cannot represent the failure mode it was built to make queryable.
    #[test]
    fn schema_can_represent_the_two_clusters_nic_asymmetry() {
        let ont = infra_ontology();
        let iface = ont
            .object_types
            .iter()
            .find(|o| o.object_type_id == "infra.network_interface")
            .expect("network_interface object type");
        assert!(iface.property_types.iter().any(|p| p.name == "speed_gbps"));
        let bond = ont
            .object_types
            .iter()
            .find(|o| o.object_type_id == "infra.bond")
            .expect("bond object type");
        assert!(bond.property_types.iter().any(|p| p.name == "mode"));
        // cluster-a: interface with no bond membership is representable (no `infra.lt.interface_bond`
        // instance required) — cluster-b: interface WITH bond membership is representable via
        // that same link. Both sides of the asymmetry are expressible with the same two types.
        assert!(ont
            .link_types
            .iter()
            .any(|l| l.link_type_id == "infra.lt.interface_bond"));
    }
}
