//! Nested object XML: a generic, fictional inventory in which objects nest inside their parents.
//!
//! ```text
//! <inventory>
//!   <Region id="R1">
//!     <Site id="SITE0001">
//!       <Equipment id="EQ1">
//!         <Container id="1"> <type>Controller</type> <attributes>...</attributes>
//!           <Container id="CELL01"> <type>Cell</type> <attributes>... carrierRef ...</attributes>
//!         <Carrier id="1"> <attributes>... reservedBy ...</attributes>
//! ```
//!
//! It exercises what the XML object index must handle: objects identified by an `id` attribute,
//! a generic `Container` whose class comes from its `type` child, paths built from ancestors
//! (`Region=R1,Site=SITE0001,Equipment=EQ1,Controller=1,Cell=CELL01`), attributes that reference
//! other objects by path, and a few deliberate anomalies for checks to find.

use std::fmt::Write as _;
use std::io::{self, Write};

use crate::rng::Rng;

pub struct XmlOptions {
    /// Fraction of cells with a deliberate problem: a reference to a missing carrier, a
    /// back-reference that points elsewhere, or an out-of-range value.
    pub anomaly_rate: f64,
}

impl Default for XmlOptions {
    fn default() -> Self {
        XmlOptions {
            anomaly_rate: 0.001,
        }
    }
}

const SITES_PER_REGION: u64 = 500;

/// Writes the document, adding sites until at least `target` bytes are written, then closing
/// every open element. Returns the bytes written.
pub fn generate(
    out: &mut dyn Write,
    opts: &XmlOptions,
    target: u64,
    rng: &mut Rng,
) -> io::Result<u64> {
    let mut chunk = String::with_capacity(64 * 1024);
    chunk.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    chunk.push_str("<inventory xmlns=\"urn:example:inventory\" generator=\"mlog-gen\">\n");
    let mut written = 0u64;
    let mut site = 0u64;
    let mut region = 0u64;
    loop {
        if site.is_multiple_of(SITES_PER_REGION) {
            if region > 0 {
                chunk.push_str("  </Region>\n");
            }
            region += 1;
            let _ = writeln!(chunk, "  <Region id=\"R{region}\">");
        }
        site += 1;
        write_site(&mut chunk, opts, rng, region, site);
        out.write_all(chunk.as_bytes())?;
        written += chunk.len() as u64;
        chunk.clear();
        if written >= target {
            break;
        }
    }
    chunk.push_str("  </Region>\n</inventory>\n");
    out.write_all(chunk.as_bytes())?;
    written += chunk.len() as u64;
    Ok(written)
}

fn write_site(s: &mut String, opts: &XmlOptions, rng: &mut Rng, region: u64, site: u64) {
    let site_path = format!("Region=R{region},Site=SITE{site:04}");
    let equipment_path = format!("{site_path},Equipment=EQ1");
    let cells = rng.range(1, 6);
    let carriers = cells;

    let _ = writeln!(s, "    <Site id=\"SITE{site:04}\">");
    let _ = writeln!(s, "      <Equipment id=\"EQ1\">");

    // The controller: a Container whose class comes from its <type> child.
    s.push_str("        <Container id=\"1\">\n");
    s.push_str("          <type>Controller</type>\n");
    s.push_str("          <attributes>\n");
    let _ = writeln!(s, "            <name>controller-{site:04}</name>");
    let _ = writeln!(
        s,
        "            <capacity>{}</capacity>",
        rng.pick(&[2000, 4000, 8000])
    );
    let _ = writeln!(
        s,
        "            <software>{}.{}.{}</software>",
        rng.range(20, 26),
        rng.below(4),
        rng.below(30)
    );
    s.push_str("            <state>ENABLED</state>\n");
    s.push_str("          </attributes>\n");

    for cell in 1..=cells {
        // 1: reference to a carrier that doesn't exist; 2: out-of-range power.
        let anomaly = if rng.chance(opts.anomaly_rate) {
            rng.range(1, 2)
        } else {
            0
        };
        let carrier = if anomaly == 1 { 99 } else { cell };
        let _ = writeln!(s, "          <Container id=\"CELL{cell:02}\">");
        s.push_str("            <type>Cell</type>\n");
        s.push_str("            <attributes>\n");
        let _ = writeln!(s, "              <cellId>{}</cellId>", site * 10 + cell);
        let _ = writeln!(
            s,
            "              <physicalId>{}</physicalId>",
            rng.below(1008)
        );
        let _ = writeln!(s, "              <areaCode>{}</areaCode>", 1000 + region);
        let power = if anomaly == 2 {
            99_999
        } else {
            rng.range(10, 46)
        };
        let _ = writeln!(s, "              <maxPower>{power}</maxPower>");
        let _ = writeln!(
            s,
            "              <frequency>{}</frequency>",
            rng.pick(&[3500, 3600, 2600, 700])
        );
        let _ = writeln!(
            s,
            "              <bandwidth>{}</bandwidth>",
            rng.pick(&[20, 40, 60, 100])
        );
        s.push_str("              <adminState>UNLOCKED</adminState>\n");
        let _ = writeln!(
            s,
            "              <operState>{}</operState>",
            rng.pick(&["ENABLED", "ENABLED", "ENABLED", "DISABLED"])
        );
        s.push_str("              <timers>\n");
        let _ = writeln!(
            s,
            "                <inactivity>{}</inactivity>",
            rng.pick(&[10, 20, 50, 100])
        );
        let _ = writeln!(
            s,
            "                <keepAlive>{}</keepAlive>",
            rng.pick(&[30, 60, 120])
        );
        s.push_str("              </timers>\n");
        for extra in 1..=rng.range(10, 25) {
            let _ = writeln!(
                s,
                "              <param{extra}>{}</param{extra}>",
                rng.below(256)
            );
        }
        let _ = writeln!(
            s,
            "              <carrierRef>{equipment_path},Carrier={carrier}</carrierRef>"
        );
        s.push_str("            </attributes>\n");
        s.push_str("          </Container>\n");
    }
    s.push_str("        </Container>\n");

    for carrier in 1..=carriers {
        let _ = writeln!(s, "        <Carrier id=\"{carrier}\">");
        s.push_str("          <attributes>\n");
        let _ = writeln!(
            s,
            "            <arfcn>{}</arfcn>",
            rng.range(100_000, 700_000)
        );
        let _ = writeln!(s, "            <txPower>{}</txPower>", rng.range(10, 46));
        // Anomaly: the back-reference names a different (possibly missing) cell.
        let back = if rng.chance(opts.anomaly_rate) {
            carrier + 1
        } else {
            carrier
        };
        let _ = writeln!(
            s,
            "            <reservedBy>{equipment_path},Controller=1,Cell=CELL{back:02}</reservedBy>"
        );
        s.push_str("          </attributes>\n");
        s.push_str("        </Carrier>\n");
    }
    s.push_str("      </Equipment>\n");
    s.push_str("    </Site>\n");
}
