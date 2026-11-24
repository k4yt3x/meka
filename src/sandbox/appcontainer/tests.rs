use std::path::PathBuf;

use super::*;

/// Each newer bit from the build that introduced it, since the kernel refuses a bit it does
/// not know: the classic eight alone on 22H1, the IME bit from 22H2, injection from 24H2.
#[test]
fn the_ui_restrictions_grow_with_the_build() {
    assert_eq!(ui_restrictions_for_build(0), 0xff);
    assert_eq!(ui_restrictions_for_build(22000), 0xff);
    assert_eq!(ui_restrictions_for_build(22621), 0x1ff);
    assert_eq!(ui_restrictions_for_build(26099), 0x1ff);
    assert_eq!(ui_restrictions_for_build(26100), 0x3ff);
    assert_eq!(ui_restrictions_for_build(26300), 0x3ff);
}

fn paths(items: &[&str]) -> Vec<PathBuf> {
    items.iter().map(PathBuf::from).collect()
}

fn inputs<'a>(
    version: (u16, u16),
    network: Network,
    writable: &'a [PathBuf],
    readable: Option<&'a [PathBuf]>,
    drive_roots: &'a [PathBuf],
    private: &'a [PathBuf],
) -> PolicyInputs<'a> {
    PolicyInputs {
        version,
        network,
        writable,
        readable,
        drive_roots,
        private,
        ui_restrictions: 0x3ff,
    }
}

/// `read` reads every drive and writes nowhere, `workspace` writes beneath its roots, a
/// confined read boundary replaces the drive roots with the readable paths, and Meka's
/// directories are denied at every level.
#[test]
fn the_policy_follows_the_level_and_the_read_boundary() {
    let drives = paths(&["C:\\", "D:\\"]);
    let private = paths(&["C:\\Users\\me\\AppData\\Roaming\\meka"]);
    let work = paths(&["C:\\work"]);
    let readable = paths(&["C:\\Windows", "C:\\Program Files", "C:\\work"]);

    let read = policy_for(&inputs((1, 1), Network::Host, &[], None, &drives, &private));
    assert!(read.read_write.is_empty());
    assert_eq!(read.read_only, ["C:\\", "D:\\"]);
    assert_eq!(read.deny, ["C:\\Users\\me\\AppData\\Roaming\\meka"]);
    assert_eq!(read.ui_restrictions, 0x3ff);
    assert_eq!(read.version, (1, 1));

    let workspace = policy_for(&inputs(
        (1, 1),
        Network::Host,
        &work,
        None,
        &drives,
        &private,
    ));
    assert_eq!(workspace.read_write, ["C:\\work"]);
    assert_eq!(workspace.read_only, ["C:\\", "D:\\"]);

    let confined = policy_for(&inputs(
        (1, 1),
        Network::Host,
        &work,
        Some(&readable),
        &drives,
        &private,
    ));
    assert_eq!(
        confined.read_only,
        ["C:\\Windows", "C:\\Program Files"],
        "the readable paths replace the drive roots, and a writable root is not among them"
    );
    assert_eq!(confined.read_write, ["C:\\work"]);
    // Joined rather than spelled with a backslash, so the path is beneath the root on the
    // platform the test runs on: a backslash is not a separator on Unix.
    let nested = [
        PathBuf::from("C:\\work").join("sub"),
        PathBuf::from("C:\\work"),
        PathBuf::from("D:\\"),
    ];
    let nested = policy_for(&inputs(
        (1, 1),
        Network::Host,
        &work,
        Some(&nested),
        &drives,
        &private,
    ));
    assert_eq!(
        nested.read_only,
        ["D:\\"],
        "a path beneath a writable root is covered by it and stays off the read-only list"
    );
}

/// `none` is no capability and an egress table that denies; `host` and `remote` carry the two
/// network capabilities and an allowing table, told apart by the 1.1 ingress table's loopback
/// exemption; on 1.0 there is no ingress table at all.
#[test]
fn the_network_tables_follow_the_setting_and_the_schema() {
    let policy =
        |version, network| policy_for(&inputs(version, network, &[], None, &[], &[])).clone();
    let none = policy((1, 1), Network::None);
    assert!(none.capabilities.is_empty());
    assert_eq!(none.network, NetworkTables {
        egress_allow: false,
        ingress: None
    });
    let host = policy((1, 1), Network::Host);
    assert_eq!(host.capabilities, [
        "internetClient",
        "privateNetworkClientServer"
    ]);
    assert_eq!(host.network, NetworkTables {
        egress_allow: true,
        ingress: Some(Ingress {
            allow: true,
            host_loopback: true
        })
    });
    let remote = policy((1, 1), Network::Remote);
    assert_eq!(remote.capabilities, host.capabilities);
    assert_eq!(remote.network, NetworkTables {
        egress_allow: true,
        ingress: Some(Ingress {
            allow: false,
            host_loopback: false
        })
    });
    for network in [Network::Host, Network::Remote] {
        let old = policy((1, 0), network);
        assert_eq!(old.capabilities, host.capabilities);
        assert_eq!(
            old.network,
            NetworkTables {
                egress_allow: true,
                ingress: None
            },
            "{network}: schema 1.0 has no ingress table"
        );
    }
}

/// A reader for the blobs the tests decode: the root offset, the identifier, and tables by
/// their vtables, the way any FlatBuffers reader walks them. Enough of the format to read
/// every field this schema has, and nothing the encoder could share with it.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn u8_at(&self, at: usize) -> u8 {
        *self.bytes.get(at).expect("in bounds")
    }

    fn u16_at(&self, at: usize) -> u16 {
        let bytes = self.bytes.get(at..at + 2).expect("in bounds");
        u16::from_le_bytes([bytes[0], bytes[1]])
    }

    fn u32_at(&self, at: usize) -> u32 {
        let bytes = self.bytes.get(at..at + 4).expect("in bounds");
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    fn u64_at(&self, at: usize) -> u64 {
        let bytes: [u8; 8] = self
            .bytes
            .get(at..at + 8)
            .expect("in bounds")
            .try_into()
            .expect("eight bytes");
        u64::from_le_bytes(bytes)
    }

    fn identifier(&self) -> &'a [u8] {
        self.bytes.get(4..8).expect("an identifier")
    }

    fn root(&self) -> usize {
        self.u32_at(0) as usize
    }

    /// The position of field `index` of the table at `table`, or `None` when absent.
    fn field(&self, table: usize, index: usize) -> Option<usize> {
        let soffset = self.u32_at(table) as i32;
        let vtable = (table as i64 - i64::from(soffset)) as usize;
        let vtable_size = self.u16_at(vtable) as usize;
        let slot = 4 + 2 * index;
        if slot + 2 > vtable_size {
            return None;
        }
        let offset = self.u16_at(vtable + slot) as usize;
        (offset != 0).then_some(table + offset)
    }

    /// The target of the offset field at `at`.
    fn follow(&self, at: usize) -> usize {
        at + self.u32_at(at) as usize
    }

    fn string_at(&self, at: usize) -> String {
        let length = self.u32_at(at) as usize;
        let bytes = self.bytes.get(at + 4..at + 4 + length).expect("in bounds");
        assert_eq!(self.u8_at(at + 4 + length), 0, "a string ends in NUL");
        String::from_utf8(bytes.to_vec()).expect("UTF-8")
    }

    fn strings_at(&self, at: usize) -> Vec<String> {
        let length = self.u32_at(at) as usize;
        (0..length)
            .map(|index| {
                let slot = at + 4 + 4 * index;
                self.string_at(self.follow(slot))
            })
            .collect()
    }

    fn table_field(&self, table: usize, index: usize) -> Option<usize> {
        self.field(table, index).map(|at| self.follow(at))
    }

    fn string_field(&self, table: usize, index: usize) -> Option<String> {
        self.table_field(table, index).map(|at| self.string_at(at))
    }

    fn strings_field(&self, table: usize, index: usize) -> Vec<String> {
        self.table_field(table, index)
            .map(|at| self.strings_at(at))
            .unwrap_or_default()
    }

    fn byte_field(&self, table: usize, index: usize) -> u8 {
        self.field(table, index).map_or(0, |at| self.u8_at(at))
    }

    /// The whole blob as the policy it encodes.
    fn decode(&self) -> Policy {
        assert_eq!(self.identifier(), b"PSEC");
        let root = self.root();
        let version = self.field(root, 0).expect("the version is required");
        let network = self
            .table_field(root, 7)
            .expect("the network policy is written");
        let egress = self
            .table_field(network, 1)
            .expect("the egress table is written");
        let ingress = self.table_field(network, 3).map(|ingress| Ingress {
            allow: self.byte_field(ingress, 0) == 1,
            host_loopback: self.byte_field(ingress, 1) == 1,
        });
        assert!(self.field(network, 0).is_none(), "no proxy");
        assert!(self.field(network, 2).is_none(), "no peer");
        assert!(self.field(root, 2).is_none(), "win32k calls stay allowed");
        assert!(self.field(root, 8).is_none(), "no enumerate list");
        Policy {
            version: (self.u16_at(version), self.u16_at(version + 2)),
            capabilities: self
                .string_field(root, 1)
                .map(|joined| joined.split(',').map(str::to_string).collect())
                .unwrap_or_default(),
            ui_restrictions: self.field(root, 3).map_or(0, |at| self.u64_at(at) as u32),
            read_write: self.strings_field(root, 4),
            read_only: self.strings_field(root, 5),
            deny: self.strings_field(root, 6),
            network: NetworkTables {
                egress_allow: self.byte_field(egress, 0) == 1,
                ingress,
            },
        }
    }
}

fn sample_policies() -> Vec<Policy> {
    let drives = paths(&["C:\\", "D:\\"]);
    let private = paths(&[
        "C:\\Users\\me\\AppData\\Roaming\\meka",
        "C:\\Users\\me\\AppData\\Local\\meka",
    ]);
    let work = paths(&["C:\\work", "D:\\more work"]);
    let readable = paths(&[
        "C:\\Windows",
        "C:\\Program Files",
        "C:\\Program Files (x86)",
    ]);
    vec![
        policy_for(&inputs((1, 1), Network::Host, &[], None, &drives, &private)),
        policy_for(&inputs(
            (1, 1),
            Network::Remote,
            &work,
            Some(&readable),
            &drives,
            &private,
        )),
        policy_for(&inputs((1, 0), Network::None, &work, None, &drives, &[])),
        policy_for(&inputs((1, 0), Network::Remote, &[], None, &[], &[])),
    ]
}

/// Every field survives a round trip through the blob, including an absent vector, an
/// absent ingress table and a denying egress table, which the encoder leaves out rather than
/// writes as defaults.
#[test]
fn the_blob_decodes_to_the_policy_it_encodes() {
    for policy in sample_policies() {
        let bytes = encode(&policy);
        let decoded = Reader { bytes: &bytes }.decode();
        assert_eq!(decoded, policy);
    }
}

/// Not a test but the recipe that checks the encoder against the official reader after a
/// change: prints each sample blob as hex, which the spike's `spec-tool verify` parses with
/// mxc's generated bindings over the `flatbuffers` crate. Run with `--ignored --nocapture`.
#[test]
#[ignore = "a recipe for the official verifier, not a check"]
fn dump_sample_blobs_for_the_official_verifier() {
    for (index, policy) in sample_policies().iter().enumerate() {
        let hex: Vec<String> = encode(policy).iter().map(|b| format!("{b:02x}")).collect();
        println!("BLOB {index} {}", hex.join(" "));
    }
}

/// The scalars sit where a reader expects them: the 64-bit mask on an 8-byte boundary from the
/// buffer's start, every table on a 4-byte one, which is what the verifier in the official
/// reader checks before it reads anything.
#[test]
fn the_blob_s_scalars_are_aligned() {
    for policy in sample_policies() {
        let bytes = encode(&policy);
        let reader = Reader { bytes: &bytes };
        let root = reader.root();
        assert_eq!(root % 4, 0);
        let mask = reader.field(root, 3).expect("the mask is written");
        assert_eq!(mask % 8, 0, "the u64 at {mask} is 8-aligned");
        for index in [4, 5, 6] {
            if let Some(vector) = reader.table_field(root, index) {
                assert_eq!(vector % 4, 0);
            }
        }
        let network = reader.table_field(root, 7).expect("network");
        assert_eq!(network % 4, 0);
    }
}

/// The blobs mxc's generated encoder produces for the same four policies (the spike's
/// `spec-tool dump`), decoded by the same reader, carry the same fields as Meka's: the two
/// encoders agree on the schema's slots, enums and defaults, whatever bytes they lay them
/// out in.
#[test]
fn the_official_encoder_s_blobs_decode_to_the_same_policies() {
    let goldens: [&str; 4] = [
        include_str!("golden-read-host-11.hex"),
        include_str!("golden-workspace-remote-confined-11.hex"),
        include_str!("golden-workspace-none-10.hex"),
        include_str!("golden-bare-remote-10.hex"),
    ];
    for (golden, policy) in goldens.iter().zip(sample_policies()) {
        let bytes: Vec<u8> = golden
            .split_whitespace()
            .map(|pair| u8::from_str_radix(pair, 16).expect("hex"))
            .collect();
        assert_eq!(Reader { bytes: &bytes }.decode(), policy);
    }
}
