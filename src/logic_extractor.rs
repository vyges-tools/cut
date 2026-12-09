// SPDX-License-Identifier: Apache-2.0
//! The logic cut behind a set of end points: the combinational cells ABC can re-map, back from the
//! end points to registers, ports and unsupported cells.
//!
//! [`build_logic_cut`] is `BuildLogicCut`'s sequence: [`get_cut_vertices`],
//! [`add_missing_vertices`], [`filter_vertices_on_endpoint_cells`], [`get_primary_inputs`],
//! [`get_primary_outputs`],
//! [`get_cut_instances`], [`filter_undriven_outputs`], then the boundary pins' nets. Every result
//! the reference keeps in a hashed or pointer-ordered set is a SET here: its consumers sort it by id
//! before anything depends on its order.

use std::collections::{BTreeSet, HashMap};

use crate::abc_library::AbcLibrary;
use crate::design::CutDesign;
use crate::facts::Facts;

/// The timer's vertices over the design: a vertex's pin is `inst/term` or a port's name.
pub struct View<'a> {
    pub f: &'a Facts,
    pub d: &'a dyn CutDesign,
    by_pin: HashMap<&'a str, usize>,
}

impl<'a> View<'a> {
    pub fn new(f: &'a Facts, d: &'a dyn CutDesign) -> View<'a> {
        View { f, d, by_pin: f.pin.iter().enumerate().map(|(v, p)| (p.as_str(), v)).collect() }
    }

    /// `graph->vertex(network->vertexId(pin))`.
    pub fn vertex(&self, pin: &str) -> Option<usize> {
        self.by_pin.get(pin).copied()
    }

    /// The instance and terminal of vertex `v`'s pin; `None` for a port.
    pub fn iterm(&self, v: usize) -> Option<(&str, &str)> {
        let inst = self.f.inst[v].as_deref()?;
        Some((inst, &self.f.pin[v][inst.len() + 1..]))
    }

    /// `network->net(pin)` (a port's `net(term(pin))`).
    pub fn net_of(&self, v: usize) -> Option<String> {
        match self.iterm(v) {
            Some((i, t)) => Some(self.d.inst_iterms(i).into_iter().find(|it| it.mterm == t)?.net?),
            None => self.d.bterm_net(&self.f.pin[v]),
        }
    }

    /// `network->direction(pin)` as input / output: an instance terminal's own direction (power
    /// and ground terminals are neither); a port as its direction.
    pub fn is_input(&self, inst: &str, mterm: &str) -> bool {
        self.d.inst_iterms(inst).iter().any(|it| it.mterm == mterm && it.io_type == "INPUT" && is_signal(&it.sig_type))
    }

    pub fn is_output(&self, inst: &str, mterm: &str) -> bool {
        self.d.inst_iterms(inst).iter().any(|it| it.mterm == mterm && it.io_type == "OUTPUT" && is_signal(&it.sig_type))
    }

    /// `network->connectedPinIterator`: every pin on the net, instance terminals then ports, as
    /// pin names.
    pub fn net_pins(&self, net: &str) -> Vec<String> {
        let mut pins: Vec<String> = self.d.net_iterms(net).into_iter().map(|(i, t)| format!("{i}/{t}")).collect();
        pins.extend(self.d.net_bterms(net).into_iter().map(|(b, _)| b));
        pins
    }

    /// `network->drivers(net)`: the net's output (or inout) instance terminals and its input (or
    /// inout) ports, as pin names.
    pub fn drivers(&self, net: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .d
            .net_iterms(net)
            .into_iter()
            .filter(|(i, t)| self.d.inst_iterms(i).iter().any(|it| &it.mterm == t && matches!(it.io_type.as_str(), "OUTPUT" | "INOUT") && is_signal(&it.sig_type)))
            .map(|(i, t)| format!("{i}/{t}"))
            .collect();
        out.extend(self.d.net_bterms(net).into_iter().filter(|(_, io)| matches!(io.as_str(), "INPUT" | "INOUT")).map(|(b, _)| b));
        out
    }

    /// The instance a pin name belongs to; `None` for a port.
    pub fn pin_inst(&self, pin: &str) -> Option<String> {
        match self.vertex(pin) {
            Some(v) => self.f.inst[v].clone(),
            None => pin.rsplit_once('/').map(|(i, _)| i.to_string()),
        }
    }
}

fn is_signal(sig_type: &str) -> bool {
    !matches!(sig_type, "POWER" | "GROUND")
}

/// The cut: its boundary nets (sets, by name) and its instances (a set, by name).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogicCut {
    pub primary_inputs: BTreeSet<String>,
    pub primary_outputs: BTreeSet<String>,
    pub instances: BTreeSet<String>,
}

impl LogicCut {
    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }
}

/// `BuildLogicCut`.
pub fn build_logic_cut(view: &View, endpoints: &[usize], lib: &AbcLibrary) -> Result<LogicCut, String> {
    let cut_vertices = get_cut_vertices(view, endpoints, lib);
    let cut_vertices = add_missing_vertices(view, endpoints, &cut_vertices, lib)?;
    let cut_vertices = filter_vertices_on_endpoint_cells(view, endpoints, &cut_vertices);
    let primary_inputs = get_primary_inputs(view, endpoints, &cut_vertices);
    let primary_outputs = get_primary_outputs(view, endpoints, &cut_vertices);
    let instances = get_cut_instances(view, &cut_vertices);
    let filtered = filter_undriven_outputs(view, &primary_outputs, &instances);
    Ok(LogicCut { primary_inputs: convert_io_pins_to_nets(view, &primary_inputs)?, primary_outputs: convert_io_pins_to_nets(view, &filtered)?, instances })
}

/// `GetCutVertices`: a backward breadth-first search from the end points with
/// `SearchPredCombAbcSupport` — a vertex's fanin is entered only when the vertex is searched to
/// (not a constant), through an edge `SearchPred1` crosses that is not a register clock-to-Q or
/// latch D-to-Q edge, from a vertex that is not a constant and whose instance's cell is a
/// supported (single-output) library cell. Returns the vertices reached, the end points included.
pub fn get_cut_vertices(view: &View, endpoints: &[usize], lib: &AbcLibrary) -> BTreeSet<usize> {
    let f = view.f;
    let supported = |v: usize| f.inst[v].as_deref().is_some_and(|i| lib.is_supported_cell(&view.d.inst_master(i)));
    let mut seen: BTreeSet<usize> = endpoints.iter().copied().collect();
    let mut queue: Vec<usize> = endpoints.to_vec();
    while let Some(v) = queue.pop() {
        if !f.to_ok[v] {
            continue;
        }
        for &e in &f.in_edges[v] {
            let (from, _, thru) = f.edges[e];
            if f.from_ok[from] && thru && supported(from) && seen.insert(from) {
                queue.push(from);
            }
        }
    }
    seen
}

/// `AddMissingVertices`: every input terminal of the instance of each non-end-point cut vertex
/// joins the cut, and, where the terminal is constant, the tie cell driving it (the net's one
/// driver, CUT-0047 otherwise) when the driving PORT is a constant port ([`is_constant_driver`]).
pub fn add_missing_vertices(view: &View, endpoints: &[usize], cut: &BTreeSet<usize>, lib: &AbcLibrary) -> Result<BTreeSet<usize>, String> {
    let ends: BTreeSet<usize> = endpoints.iter().copied().collect();
    let mut out = cut.clone();
    for &v in cut {
        if ends.contains(&v) {
            continue;
        }
        let Some(inst) = view.f.inst[v].clone() else {
            return Err(format!("resynth: port {} inside the cut (the top instance's pins) is not modelled", view.f.pin[v]));
        };
        for it in view.d.inst_iterms(&inst) {
            let pin = format!("{inst}/{}", it.mterm);
            let Some(u) = view.vertex(&pin) else { continue };
            if out.contains(&u) || !view.is_input(&inst, &it.mterm) {
                continue;
            }
            out.insert(u);
            if view.f.from_ok[u] {
                continue;
            }
            let drivers = it.net.as_deref().map(|n| view.drivers(n)).unwrap_or_default();
            if drivers.len() != 1 {
                return Err(format!("[ERROR CUT-0047] constant vertex: {pin} should have exactly one constant driver. Has {}, please report this internal error.", drivers.len()));
            }
            let Some(driver_inst) = view.pin_inst(&drivers[0]) else {
                return Err(format!("resynth: {pin} is constant from port {} (the top instance's cell) — not modelled", drivers[0]));
            };
            if !is_constant_driver(view, &driver_inst, &drivers[0], lib) {
                continue;
            }
            if let Some(c) = view.vertex(&drivers[0]) {
                out.insert(c);
            }
        }
    }
    Ok(out)
}

/// `GetConstantVertexIfExists`'s test, the pin's rule (upstream b3c8f8befe): the driver PIN's port
/// is the cell's constant-1 or constant-0 port ([`is_constant_port`]).
fn is_constant_driver(view: &View, driver_inst: &str, driver_pin: &str, lib: &AbcLibrary) -> bool {
    is_constant_port(lib, &view.d.inst_master(driver_inst), &driver_pin[driver_inst.len() + 1..])
}

/// `IsConst1Port || IsConst0Port`: a PORT's constness — not "the cell is a constant cell"
/// (`IsConstCell`, dropped in 76818899c9), which a multi-output tie answers for a port that is not
/// its recorded constant port. Unchanged after the pin (4155ac31..a6e7f507).
pub fn is_constant_port(lib: &AbcLibrary, cell: &str, port: &str) -> bool {
    lib.is_const1_port(cell, port) || lib.is_const0_port(cell, port)
}

/// `FilterVerticesOnEndpointCells` (OpenROAD #12123): every vertex whose instance is the instance of
/// an end point leaves the cut, the end points themselves included. An end point on a
/// combinational cell (a clock-gating enable, a data-check pin) thereby keeps its whole cell out of
/// the cut, and the nets around that cell become the cut's boundary. A port's instance is the top
/// instance (`dbNetwork::instance` of a port), so an end point on a port takes every port vertex
/// with it; `None` stands for the top instance here.
pub fn filter_vertices_on_endpoint_cells(view: &View, endpoints: &[usize], cut: &BTreeSet<usize>) -> BTreeSet<usize> {
    let endpoint_instances: BTreeSet<Option<&str>> = endpoints.iter().map(|&v| view.f.inst[v].as_deref()).collect();
    cut.iter().copied().filter(|&v| !endpoint_instances.contains(&view.f.inst[v].as_deref())).collect()
}

/// `GetPrimaryInputs`: each non-end-point cut vertex on a net with drivers, none of them in the
/// cut.
pub fn get_primary_inputs(view: &View, endpoints: &[usize], cut: &BTreeSet<usize>) -> BTreeSet<usize> {
    let pins: BTreeSet<&str> = cut.iter().map(|&v| view.f.pin[v].as_str()).collect();
    cut.iter()
        .copied()
        .filter(|v| !endpoints.contains(v))
        .filter(|&v| {
            let drivers = view.net_of(v).map(|n| view.drivers(&n)).unwrap_or_default();
            !drivers.is_empty() && !drivers.iter().any(|d| pins.contains(d.as_str()))
        })
        .collect()
}

/// `GetPrimaryOutputs`: the end points, and every pin outside the cut on the net of a cut output
/// terminal.
pub fn get_primary_outputs(view: &View, endpoints: &[usize], cut: &BTreeSet<usize>) -> BTreeSet<usize> {
    let pins: BTreeSet<&str> = cut.iter().map(|&v| view.f.pin[v].as_str()).collect();
    let mut out: BTreeSet<usize> = endpoints.iter().copied().collect();
    for &v in cut {
        let Some((inst, term)) = view.iterm(v) else { continue };
        if !view.is_output(inst, term) {
            continue;
        }
        let Some(net) = view.net_of(v) else { continue };
        for p in view.net_pins(&net) {
            if !pins.contains(p.as_str()) {
                if let Some(u) = view.vertex(&p) {
                    out.insert(u);
                }
            }
        }
    }
    out
}

/// `GetCutInstances`: the instances of the cut's vertices. The end points' instances are no longer
/// removed here (OpenROAD #12123): [`filter_vertices_on_endpoint_cells`] has already taken their
/// vertices out of the cut.
pub fn get_cut_instances(view: &View, cut: &BTreeSet<usize>) -> BTreeSet<String> {
    cut.iter().filter_map(|&v| view.f.inst[v].clone()).collect()
}

/// `FilterUndrivenOutputs`: the primary outputs whose net an output terminal of a cut instance
/// drives.
pub fn filter_undriven_outputs(view: &View, outputs: &BTreeSet<usize>, instances: &BTreeSet<String>) -> BTreeSet<usize> {
    outputs
        .iter()
        .copied()
        .filter(|&v| {
            view.net_of(v).is_some_and(|net| {
                view.d.net_iterms(&net).iter().any(|(i, t)| instances.contains(i) && view.is_output(i, t))
            })
        })
        .collect()
}

/// `ConvertIoPinsToNets`: the nets of the pins (CUT-0048 for a pin on no net).
pub fn convert_io_pins_to_nets(view: &View, pins: &BTreeSet<usize>) -> Result<BTreeSet<String>, String> {
    pins.iter().map(|&v| view.net_of(v).ok_or_else(|| format!("[ERROR CUT-0048] primary input pin {} connected to null net", view.f.pin[v]))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abc_library::test_lib;
    use vyges_abc_lib::Abc;

    /// Rule (`GetConstantVertexIfExists`, upstream b3c8f8befe): a tie driver joins the cut when
    /// ITS port is the cell's constant port. TIELL's two constant-0 outputs record only the first
    /// (L1), so a pin driven by L2 is not a constant driver, though the cell is a constant cell.
    #[test]
    fn a_constant_driver_is_asked_by_its_port() {
        let l = test_lib::lib(test_lib::TIES);
        let abc = Abc::start().unwrap();
        let t = test_lib::tie_library(&abc, &l);
        assert!(is_constant_port(&t, "TIEHL", "HI") && is_constant_port(&t, "TIEHL", "LO"));
        assert!(is_constant_port(&t, "TIELL", "L1") && !is_constant_port(&t, "TIELL", "L2"));
        assert!(!is_constant_port(&t, "INV", "Y"));
    }

    /// The upstream TestAbc design `combinational_endpoint.v` (OpenROAD #12123), as the timer
    /// hands it to the cut: instances, masters, nets and ports, and the graph's vertices and edges.
    mod endpoint_design {
        use super::super::*;
        use crate::blif::{BlifDesign, ITerm};
        use crate::design::CutDesign;

        pub const LIB: &str = r#"library (ce) {
            time_unit : "1ns" ; capacitive_load_unit (1, ff) ; leakage_power_unit : "1nW" ;
            lu_table_template (t) { variable_1 : input_net_transition ; variable_2 : total_output_net_capacitance ; index_1 ("0.01, 0.1") ; index_2 ("1, 10") ; }
            cell (AND2_X1) { area : 1.0 ;
                pin (A1) { direction : input ; capacitance : 1.0 ; } pin (A2) { direction : input ; capacitance : 1.0 ; }
                pin (ZN) { direction : output ; function : "(A1 & A2)" ; ARCS_A1 ARCS_A2 } }
            cell (OR2_X1) { area : 1.0 ;
                pin (A1) { direction : input ; capacitance : 1.0 ; } pin (A2) { direction : input ; capacitance : 1.0 ; }
                pin (ZN) { direction : output ; function : "(A1 | A2)" ; ARCS_A1 ARCS_A2 } }
            cell (BUF_X1) { area : 1.0 ;
                pin (A) { direction : input ; capacitance : 1.0 ; }
                pin (Z) { direction : output ; function : "A" ; ARCS_A } }
            cell (LOGIC0_X1) { area : 1.0 ; pin (Z) { direction : output ; function : "0" ; } }
            cell (DFF_X1) { area : 4.0 ; ff (IQ, IQN) { clocked_on : "CK" ; next_state : "D" ; }
                pin (CK) { direction : input ; clock : true ; capacitance : 1.0 ; }
                pin (D) { direction : input ; capacitance : 1.0 ; }
                pin (Q) { direction : output ; function : "IQ" ; } pin (QN) { direction : output ; function : "IQN" ; } }
            }"#;

        fn arcs(pin: &str) -> String {
            let t = r#"index_1 ("0.01, 0.1") ; index_2 ("1, 10") ; values ("0.01, 0.02", "0.015, 0.025") ;"#;
            format!("timing () {{ related_pin : \"{pin}\" ; timing_sense : positive_unate ; cell_rise (t) {{ {t} }} cell_fall (t) {{ {t} }} rise_transition (t) {{ {t} }} fall_transition (t) {{ {t} }} }}")
        }

        pub fn liberty() -> String {
            LIB.replace("ARCS_A1", &arcs("A1")).replace("ARCS_A2", &arcs("A2")).replace("ARCS_A", &arcs("A"))
        }

        /// `(instance, master, [(terminal, net)])`, in the netlist's order.
        type Inst = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
        pub const INSTS: &[Inst] = &[
            ("clock_gate", "AND2_X1", &[("A1", "clk"), ("A2", "enable"), ("ZN", "gated_clk")]),
            ("clock_gate2", "AND2_X1", &[("A1", "gated_clk"), ("A2", "enable2"), ("ZN", "gated_clk2")]),
            ("gated_clk2_buf", "BUF_X1", &[("A", "gated_clk2"), ("Z", "gclk2")]),
            ("flop", "DFF_X1", &[("CK", "gated_clk"), ("D", "d"), ("Q", "q"), ("QN", "")]),
            ("clock_gate3", "AND2_X1", &[("A1", "clk2"), ("A2", "enable3"), ("ZN", "gated_clk3")]),
            ("gated_clk3_buf", "BUF_X1", &[("A", "gated_clk3"), ("Z", "gclk3")]),
            ("clock_gate4", "AND2_X1", &[("A1", "gated_clk3"), ("A2", "enable4"), ("ZN", "gated_clk4")]),
            ("flop2", "DFF_X1", &[("CK", "gated_clk4"), ("D", "d"), ("Q", "q2"), ("QN", "")]),
            ("and_gate", "AND2_X1", &[("A1", "d"), ("A2", "d2"), ("ZN", "w")]),
            ("const0_gate", "LOGIC0_X1", &[("Z", "const0")]),
            ("or_gate", "OR2_X1", &[("A1", "w"), ("A2", "const0"), ("ZN", "w2")]),
            ("flop3", "DFF_X1", &[("CK", "clk"), ("D", "w2"), ("Q", "q3"), ("QN", "")]),
            ("or_gate2", "OR2_X1", &[("A1", "d"), ("A2", "d2"), ("ZN", "w3")]),
            ("or_gate2_buf", "BUF_X1", &[("A", "w3"), ("Z", "w4")]),
            ("flop4", "DFF_X1", &[("CK", "clk"), ("D", "w4"), ("Q", "q4"), ("QN", "")]),
        ];

        /// `(port, direction)`; each port is on the net of its own name.
        pub const PORTS: &[(&str, &str)] = &[
            ("clk", "INPUT"), ("clk2", "INPUT"), ("enable", "INPUT"), ("enable2", "INPUT"), ("enable3", "INPUT"), ("enable4", "INPUT"),
            ("d", "INPUT"), ("d2", "INPUT"), ("q", "OUTPUT"), ("q2", "OUTPUT"), ("q3", "OUTPUT"), ("q4", "OUTPUT"), ("gclk2", "OUTPUT"), ("gclk3", "OUTPUT"),
        ];

        fn is_output(term: &str) -> bool {
            matches!(term, "ZN" | "Z" | "Q" | "QN")
        }

        pub struct D;

        impl BlifDesign for D {
            fn inst_id(&self, inst: &str) -> u32 {
                INSTS.iter().position(|i| i.0 == inst).unwrap() as u32 + 1
            }
            fn inst_master(&self, inst: &str) -> String {
                INSTS.iter().find(|i| i.0 == inst).map(|i| i.1.to_string()).unwrap_or_default()
            }
            fn inst_iterms(&self, inst: &str) -> Vec<ITerm> {
                let Some(i) = INSTS.iter().find(|i| i.0 == inst) else { return Vec::new() };
                i.2.iter()
                    .map(|(t, n)| ITerm {
                        mterm: t.to_string(),
                        sig_type: if *t == "CK" { "CLOCK" } else { "SIGNAL" }.into(),
                        io_type: if is_output(t) { "OUTPUT" } else { "INPUT" }.into(),
                        net: (!n.is_empty()).then(|| n.to_string()),
                    })
                    .collect()
            }
            fn net_iterms(&self, net: &str) -> Vec<(String, String)> {
                INSTS.iter().flat_map(|(i, _, c)| c.iter().filter(|(_, n)| *n == net).map(move |(t, _)| (i.to_string(), t.to_string()))).collect()
            }
            fn net_bterms(&self, net: &str) -> Vec<(String, String)> {
                PORTS.iter().filter(|(p, _)| *p == net).map(|(p, d)| (p.to_string(), d.to_string())).collect()
            }
            fn master_exists(&self, _: &str) -> bool {
                true
            }
            fn master_mterms(&self, _: &str) -> Vec<String> {
                Vec::new()
            }
            fn net_exists(&self, _: &str) -> bool {
                true
            }
            fn inst_exists(&self, inst: &str) -> bool {
                INSTS.iter().any(|i| i.0 == inst)
            }
            fn iterm_exists(&self, _: &str, _: &str) -> bool {
                true
            }
            fn disconnect(&mut self, _: &str, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn destroy_net(&mut self, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn destroy_inst(&mut self, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn create_net(&mut self, _: &str) -> Result<bool, String> {
                unreachable!()
            }
            fn create_inst(&mut self, _: &str, _: &str) -> Result<bool, String> {
                unreachable!()
            }
            fn connect(&mut self, _: &str, _: &str, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }

        impl CutDesign for D {
            fn net_id(&self, _: &str) -> u32 {
                0
            }
            fn bterm_net(&self, bterm: &str) -> Option<String> {
                Some(bterm.to_string())
            }
            fn inst_dont_touch(&self, _: &str) -> bool {
                false
            }
            fn net_dont_touch(&self, _: &str) -> bool {
                false
            }
            fn new_net_name(&mut self, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        /// The timer's graph: a vertex per terminal and per port; wire edges from each net's
        /// drivers to its loads and the combinational cell arcs, all crossed by the search; a
        /// register's clock-to-Q arcs and setup checks, not crossed. The tie output and the OR
        /// input it drives are constant (not searched from or to).
        pub fn facts() -> Facts {
            let mut f = Facts::default();
            let add = |f: &mut Facts, pin: String, inst: Option<&str>| {
                let constant = pin == "const0_gate/Z" || pin == "or_gate/A2";
                f.pin.push(pin);
                f.inst.push(inst.map(str::to_string));
                f.from_ok.push(!constant);
                f.to_ok.push(!constant);
            };
            for (i, _, c) in INSTS {
                for (t, _) in c.iter() {
                    add(&mut f, format!("{i}/{t}"), Some(i));
                }
            }
            for (p, _) in PORTS {
                add(&mut f, p.to_string(), None);
            }
            let v = |f: &Facts, p: &str| f.pin.iter().position(|q| q == p).unwrap();
            let mut edges: Vec<(usize, usize, bool)> = Vec::new();
            for (i, m, c) in INSTS {
                let pin = |t: &str| format!("{i}/{t}");
                if *m == "DFF_X1" {
                    edges.push((v(&f, &pin("CK")), v(&f, &pin("Q")), false));
                    edges.push((v(&f, &pin("CK")), v(&f, &pin("QN")), false));
                    edges.push((v(&f, &pin("CK")), v(&f, &pin("D")), false));
                    continue;
                }
                let out = c.iter().find(|(t, _)| is_output(t)).unwrap().0;
                for (t, _) in c.iter().filter(|(t, _)| !is_output(t)) {
                    edges.push((v(&f, &pin(t)), v(&f, &pin(out)), true));
                }
            }
            let nets: std::collections::BTreeSet<&str> = INSTS.iter().flat_map(|i| i.2.iter().map(|c| c.1)).filter(|n| !n.is_empty()).collect();
            for net in nets {
                let mut drivers = Vec::new();
                let mut loads = Vec::new();
                for (i, _, c) in INSTS {
                    for (t, n) in c.iter() {
                        if *n == net {
                            let p = v(&f, &format!("{i}/{t}"));
                            if is_output(t) { drivers.push(p) } else { loads.push(p) }
                        }
                    }
                }
                for (p, d) in PORTS.iter().filter(|(p, _)| *p == net) {
                    if *d == "INPUT" { drivers.push(v(&f, p)) } else { loads.push(v(&f, p)) }
                }
                for &a in &drivers {
                    for &b in &loads {
                        edges.push((a, b, true));
                    }
                }
            }
            f.in_edges = vec![Vec::new(); f.pin.len()];
            f.out_edges = vec![Vec::new(); f.pin.len()];
            for (e, &(a, b, _)) in edges.iter().enumerate() {
                f.out_edges[a].push(e);
                f.in_edges[b].push(e);
            }
            f.edges = edges;
            f
        }

        /// The timer's end points: the clock-gating enables (A2 of each AND whose A1 is a
        /// clock), the two data-check pins, the register data pins, the unloaded QN pins and the
        /// output ports.
        pub const ENDPOINTS: &[&str] = &[
            "clock_gate/A2", "clock_gate2/A2", "clock_gate3/A2", "clock_gate4/A2", "or_gate/A1", "or_gate2/A1",
            "flop/D", "flop2/D", "flop3/D", "flop4/D", "flop/QN", "flop2/QN", "flop3/QN", "flop4/QN",
            "q", "q2", "q3", "q4", "gclk2", "gclk3",
        ];
    }

    /// Rule (`FilterVerticesOnEndpointCells`, OpenROAD #12123, upstream TestAbc
    /// `ExtractsCutWithCombinationalEndpointCorrectly`): after the missing vertices are added,
    /// every vertex on an end point's cell leaves the cut, so a clock gate or a data-check cell
    /// stays out of the cut WITH its pins: the nets it drives into the cut become primary inputs
    /// (gated_clk2, gated_clk3, w3) and the nets the cut drives into it primary outputs (w,
    /// const0). Before, the end-point cells' vertices stayed in the cut (only their instances were
    /// dropped), so their inputs (clk, enable…) were the boundary instead.
    #[test]
    fn end_point_cells_and_their_pins_stay_out_of_the_cut() {
        use endpoint_design::*;
        let l = crate::abc_library::test_lib::lib(&liberty());
        let abc = Abc::start().unwrap();
        let lib = crate::abc_library::build(&abc, &l, "ce.lib", &[crate::abc_library::CornerLib { index: 0, lib: &l }], &|_, _| false, &mut |_| {}).unwrap();
        let f = facts();
        let d = D;
        let view = View::new(&f, &d);
        let ends: Vec<usize> = ENDPOINTS.iter().map(|p| view.vertex(p).unwrap()).collect();
        let cut = build_logic_cut(&view, &ends, &lib).unwrap();
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
        assert_eq!(cut.instances, set(&["gated_clk2_buf", "gated_clk3_buf", "and_gate", "const0_gate", "or_gate2_buf"]));
        assert_eq!(cut.primary_inputs, set(&["gated_clk2", "gated_clk3", "d", "d2", "w3"]));
        assert_eq!(cut.primary_outputs, set(&["gclk2", "gclk3", "w", "const0", "w4"]));
    }
}
