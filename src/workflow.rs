use laminate_core::{
    analysis::{project_thermal_input, PowerModel, ThermalSolver},
    netlist::Netlist,
    verification::{verify, ThermalContext, VerificationContext},
};
use laminate_easyeda::parser::{parse_epcb2_netlist, parse_eprj3_netlist};
use laminate_thermal::SimpleThermalSolver;
use laminate_verification::default_rules;
use serde_json::{json, Value};

use crate::error::AgentWorkflowError;

pub struct WorkflowConfig {
    pub ambient_c: f64,
    pub default_power_w: f64,
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            ambient_c: 25.0,
            default_power_w: 0.0,
        }
    }
}

fn summary(netlist: &Netlist) -> Value {
    json!({
        "source": netlist.source,
        "components": netlist.components.len(),
        "nets": netlist.nets.len(),
        "warnings": netlist.warnings,
    })
}

pub fn inspect(
    schematic: &str,
    pcb: &str,
    config: &WorkflowConfig,
) -> Result<Value, AgentWorkflowError> {
    let schematic_netlist = parse_eprj3_netlist(schematic)
        .map_err(|err| AgentWorkflowError::Backend(err.to_string()))?;
    let pcb_netlist = parse_epcb2_netlist(pcb)
        .map_err(|err| AgentWorkflowError::Backend(err.to_string()))?;

    let diff = laminate_core::netlist_diff::diff_netlists(&schematic_netlist, &pcb_netlist)
        .map_err(|err| AgentWorkflowError::Backend(err.to_string()))?;

    let model = PowerModel {
        default_power_w: config.default_power_w,
        overrides: std::collections::HashMap::new(),
    };
    let thermal_input = project_thermal_input(&pcb_netlist, &model, config.ambient_c);
    let profile = SimpleThermalSolver::default()
        .solve(&thermal_input)
        .map_err(|err| AgentWorkflowError::Backend(err.to_string()))?;
    let context = VerificationContext {
        thermal: Some(ThermalContext {
            input: thermal_input,
            profile,
        }),
    };
    let rules = default_rules();
    let refs: Vec<&dyn laminate_core::verification::VerificationRule> =
        rules.iter().map(|rule| rule.as_ref()).collect();
    let report = verify(&context, &refs);

    let passed = report.passed
        && diff.mismatched_pins.is_empty()
        && diff.missing_in_pcb.is_empty()
        && diff.missing_in_schematic.is_empty();

    Ok(json!({
        "workflow": "inspect",
        "schematic": summary(&schematic_netlist),
        "pcb": summary(&pcb_netlist),
        "diff": {
            "missing_in_pcb": diff.missing_in_pcb,
            "missing_in_schematic": diff.missing_in_schematic,
            "mismatched_pins": diff.mismatched_pins,
            "accepted_pin_swaps": diff.accepted_pin_swaps,
            "net_differences": diff.net_differences,
        },
        "verification": report,
        "pass": passed,
    }))
}
