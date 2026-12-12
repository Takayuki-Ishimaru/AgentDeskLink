//! Local dummy business model for the frozen acceptance matrix. Dummy data only.

use crate::{num, scenarios};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

const MAX_AMOUNT: f64 = 1e9;
const MAX_QTY: f64 = 1e6;
const MAX_HOURS: f64 = 24.0;

#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub orders: Map<String, Value>,
    pub customers: Map<String, Value>,
    pub inventory: Map<String, Value>,
    pub references: Vec<String>,
    pub tracking: Map<String, Value>,
}

fn decimal(text: &str) -> bool {
    // ^(\d+(?:\.\d*)?|\.\d+)$
    let (whole, fraction) = match text.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (text, None),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    match fraction {
        None => !whole.is_empty() && digits(whole),
        Some(f) if whole.is_empty() => !f.is_empty() && digits(f),
        Some(f) => digits(whole) && !whole.is_empty() && digits(f),
    }
}

/// Fail-closed numeric parsing: only finite unsigned decimal literals inside [min, max].
fn num_ok(raw: &Value, min: f64, max: f64, integer: bool) -> Option<f64> {
    let n = match raw {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite())?,
        Value::String(s) => {
            let trimmed = s.trim();
            if !decimal(trimmed) {
                return None;
            }
            trimmed.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if !n.is_finite() || n < min || n > max || (integer && n.fract() != 0.0) {
        return None;
    }
    Some(n)
}
fn qty(raw: &Value) -> Option<f64> {
    num_ok(raw, 1.0, MAX_QTY, true)
}
fn amount(raw: &Value) -> Option<f64> {
    num_ok(raw, 0.0, MAX_AMOUNT, true)
}
fn pct(raw: &Value) -> Option<f64> {
    num_ok(raw, 0.0, 100.0, true)
}
fn hours(raw: &Value) -> Option<f64> {
    num_ok(raw, 0.0, MAX_HOURS, false)
}
fn text(raw: &Value) -> Option<String> {
    raw.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}
fn err(code: &str) -> Value {
    json!({ "error": code })
}
fn field(row: &Value, key: &str) -> f64 {
    row[key].as_f64().unwrap_or(0.0)
}
fn zone_base(zone: &str) -> Option<f64> {
    match zone {
        "Kanto" => Some(700.0),
        "Kansai" => Some(900.0),
        _ => None,
    }
}

macro_rules! need {
    ($value:expr, $code:expr) => {
        match $value {
            Some(v) => v,
            None => return err($code),
        }
    };
}

type Inputs = Value;

fn inventory_lookup(state: &mut State, i: &Inputs) -> Value {
    let item = need!(text(&i["item"]), "invalid_item");
    let row = need!(state.inventory.get(&item), "not_found");
    json!({"item": item, "stock": row["stock"], "unit": row["unit"]})
}
fn reserve(state: &mut State, i: &Inputs) -> Value {
    let item = need!(text(&i["item"]), "invalid_item");
    let quantity = need!(qty(&i["quantity"]), "invalid_quantity");
    let row = need!(state.inventory.get_mut(&item), "not_found");
    if field(row, "stock") < quantity {
        return err("insufficient_stock");
    }
    let remaining = field(row, "stock") - quantity;
    row["stock"] = num(remaining);
    json!({"item": item, "reserved": num(quantity), "remaining": num(remaining)})
}
fn replenish(state: &mut State, i: &Inputs) -> Value {
    let item = need!(text(&i["item"]), "invalid_item");
    let quantity = need!(qty(&i["quantity"]), "invalid_quantity");
    let row = need!(state.inventory.get_mut(&item), "not_found");
    if field(row, "stock") + quantity > MAX_AMOUNT {
        return err("invalid_quantity");
    }
    let remaining = field(row, "stock") + quantity;
    row["stock"] = num(remaining);
    json!({"item": item, "added": num(quantity), "remaining": num(remaining)})
}
fn order_lookup(state: &mut State, i: &Inputs) -> Value {
    let order = need!(text(&i["order"]), "invalid_order");
    let row = need!(state.orders.get(&order), "not_found");
    json!({"order": order, "customer": row["customer"], "total": row["total"], "status": row["status"]})
}
fn customer_lookup(state: &mut State, i: &Inputs) -> Value {
    let customer = need!(text(&i["customer"]), "invalid_customer");
    let row = need!(state.customers.get(&customer), "not_found");
    json!({"customer": customer, "name": row["name"], "limit": row["limit"]})
}
fn quote(_: &mut State, i: &Inputs) -> Value {
    let quantity = need!(qty(&i["quantity"]), "invalid_quantity");
    let unit = need!(amount(&i["unit"]), "invalid_amount");
    let discount_pct = need!(pct(&i["discount_pct"]), "invalid_percent");
    let subtotal = quantity * unit;
    if subtotal > MAX_AMOUNT {
        return err("invalid_amount");
    }
    let discount = (subtotal * discount_pct / 100.0).round();
    json!({"subtotal": num(subtotal), "discount": num(discount), "total": num(subtotal - discount)})
}
fn invoice(_: &mut State, i: &Inputs) -> Value {
    let quantity = need!(qty(&i["quantity"]), "invalid_quantity");
    let unit = need!(amount(&i["unit"]), "invalid_amount");
    let tax_pct = need!(pct(&i["tax_pct"]), "invalid_percent");
    let net = quantity * unit;
    if net > MAX_AMOUNT {
        return err("invalid_amount");
    }
    let tax = (net * tax_pct / 100.0).round();
    json!({"net": num(net), "tax": num(tax), "total": num(net + tax)})
}
fn invoice_amount(_: &mut State, i: &Inputs) -> Value {
    let net = need!(amount(&i["amount"]), "invalid_amount");
    let tax_pct = need!(pct(&i["tax_pct"]), "invalid_percent");
    let tax = (net * tax_pct / 100.0).round();
    json!({"net": num(net), "tax": num(tax), "total": num(net + tax)})
}
fn expense(_: &mut State, i: &Inputs) -> Value {
    let amount_ = need!(amount(&i["amount"]), "invalid_amount");
    let limit = need!(amount(&i["limit"]), "invalid_amount");
    json!({"amount": num(amount_), "needs_approval": amount_ > limit})
}
fn timesheet(_: &mut State, i: &Inputs) -> Value {
    let h = need!(hours(&i["hours"]), "invalid_hours");
    let rate = need!(amount(&i["rate"]), "invalid_amount");
    json!({"hours": num(h), "pay": num((h * rate).round())})
}
fn shipping(_: &mut State, i: &Inputs) -> Value {
    let weight_g = need!(qty(&i["weight_g"]), "invalid_weight");
    let zone = need!(text(&i["zone"]).filter(|z| zone_base(z).is_some()), "invalid_zone");
    let cost = zone_base(&zone).unwrap_or(0.0) + (weight_g / 1000.0).ceil() * 120.0;
    json!({"zone": zone, "weight_g": num(weight_g), "shipping": num(cost)})
}
fn payment(_: &mut State, i: &Inputs) -> Value {
    let due = need!(amount(&i["due"]), "invalid_amount");
    let paid = need!(amount(&i["paid"]), "invalid_amount");
    if paid > due {
        return err("overpayment");
    }
    json!({"due": num(due), "paid": num(paid), "balance": num(due - paid), "settled": paid == due})
}
fn expense_register(state: &mut State, i: &Inputs) -> Value {
    let reference = need!(text(&i["reference"]), "invalid_reference");
    let amount_ = need!(amount(&i["amount"]), "invalid_amount");
    if state.references.contains(&reference) {
        return err("duplicate_reference");
    }
    state.references.push(reference.clone());
    json!({"registered": true, "reference": reference, "amount": num(amount_)})
}
fn fulfill(state: &mut State, i: &Inputs) -> Value {
    let order = need!(text(&i["order"]), "invalid_order");
    let row = need!(state.orders.get_mut(&order), "not_found");
    if row["status"] != "準備中" {
        return err("invalid_status");
    }
    row["status"] = json!("出荷済");
    let tail: String = {
        let mut last: Vec<char> = order.chars().rev().take(4).collect();
        last.reverse();
        last.into_iter().collect()
    };
    let tracking = format!("TRK-{tail}");
    state.tracking.insert(order.clone(), json!(tracking));
    json!({"order": order, "status": "出荷済", "tracking": tracking})
}
fn credit_check(_: &mut State, i: &Inputs) -> Value {
    let limit = need!(amount(&i["limit"]), "invalid_amount");
    let requested = need!(amount(&i["requested"]), "invalid_amount");
    json!({"approved": requested <= limit, "remaining": num(limit - requested)})
}
fn payroll(_: &mut State, i: &Inputs) -> Value {
    let pay = need!(amount(&i["pay"]), "invalid_amount");
    let transport = need!(amount(&i["transport"]), "invalid_amount");
    let total = pay + transport;
    if total > MAX_AMOUNT {
        return err("invalid_amount");
    }
    json!({"pay": num(pay), "transport": num(transport), "total": num(total)})
}
fn add_shipping(_: &mut State, i: &Inputs) -> Value {
    let amount_ = need!(amount(&i["amount"]), "invalid_amount");
    let shipping = need!(amount(&i["shipping"]), "invalid_amount");
    let total = amount_ + shipping;
    if total > MAX_AMOUNT {
        return err("invalid_amount");
    }
    json!({"amount": num(amount_), "shipping": num(shipping), "total": num(total)})
}
fn sum_rows(_: &mut State, i: &Inputs) -> Value {
    let amounts = need!(i["amounts"].as_str(), "invalid_amounts");
    let mut values = Vec::new();
    for part in amounts.split(',') {
        values.push(need!(amount(&Value::String(part.trim().to_owned())), "invalid_amounts"));
    }
    let total: f64 = values.iter().sum();
    if total > MAX_AMOUNT {
        return err("invalid_amounts");
    }
    json!({"count": values.len(), "total": num(total)})
}
fn budget(_: &mut State, i: &Inputs) -> Value {
    let limit = need!(amount(&i["limit"]), "invalid_amount");
    let used = need!(amount(&i["used"]), "invalid_amount");
    if used > limit {
        return err("invalid_usage");
    }
    json!({"limit": num(limit), "used": num(used), "remaining": num(limit - used)})
}
fn purchase(_: &mut State, i: &Inputs) -> Value {
    let budget = need!(amount(&i["budget"]), "invalid_amount");
    let amount_ = need!(amount(&i["amount"]), "invalid_amount");
    if amount_ > budget {
        return json!({"allowed": false, "reason": "budget_exceeded", "remaining": num(budget)});
    }
    json!({"allowed": true, "amount": num(amount_), "remaining": num(budget - amount_)})
}

pub fn create_business_state() -> State {
    let seed = scenarios::seed();
    let map = |key: &str| seed[key].as_object().cloned().unwrap_or_default();
    State {
        orders: map("orders"),
        customers: map("customers"),
        inventory: map("inventory"),
        references: seed["references"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default(),
        tracking: Map::new(),
    }
}

pub fn run_workflow(state: &mut State, workflow: &str, inputs: &Value) -> Value {
    let function: fn(&mut State, &Inputs) -> Value = match workflow {
        "inventory_lookup" => inventory_lookup,
        "reserve" => reserve,
        "replenish" => replenish,
        "order_lookup" => order_lookup,
        "customer_lookup" => customer_lookup,
        "quote" => quote,
        "invoice" => invoice,
        "invoice_amount" => invoice_amount,
        "expense" => expense,
        "timesheet" => timesheet,
        "shipping" => shipping,
        "payment" => payment,
        "expense_register" => expense_register,
        "fulfill" => fulfill,
        "credit_check" => credit_check,
        "payroll" => payroll,
        "add_shipping" => add_shipping,
        "sum_rows" => sum_rows,
        "budget" => budget,
        "purchase" => purchase,
        _ => return err("unknown_workflow"),
    };
    if !inputs.is_object() {
        return err("invalid_inputs");
    }
    function(state, inputs)
}

/// Per-case state; resetting one case never touches another.
#[derive(Default)]
pub struct BusinessApp {
    states: HashMap<String, State>,
}

pub type SharedApp = Arc<Mutex<BusinessApp>>;

impl BusinessApp {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shared() -> SharedApp {
        Arc::new(Mutex::new(Self::new()))
    }

    pub fn reset(&mut self, case_id: &str) -> Result<(), String> {
        if scenarios::find(case_id).is_none() {
            return Err(format!("unknown case: {case_id}"));
        }
        self.states.insert(case_id.to_owned(), create_business_state());
        Ok(())
    }

    pub fn definition(&self, case_id: &str, index: i64) -> Option<scenarios::Stage> {
        let scenario = scenarios::find(case_id)?;
        usize::try_from(index).ok().and_then(|i| scenario.stages.get(i)).cloned()
    }

    pub fn execute(&mut self, case_id: &str, index: i64, inputs: &Value) -> Value {
        let Some(scenario) = scenarios::find(case_id) else {
            return err("unknown_case");
        };
        let state = self.states.entry(case_id.to_owned()).or_insert_with(create_business_state);
        let Some(stage) = usize::try_from(index).ok().and_then(|i| scenario.stages.get(i)) else {
            return err("unknown_stage");
        };
        run_workflow(state, &stage.workflow, inputs)
    }
}
