//! What may appear below a root: the choices, creates and fetches an operation's honest
//! transactions contain. A node outside the allowlist is a structural refusal.

use super::cc::{
    descendants, exercise_name, is_template, only_acting, single_root_exercise, template_name,
    tx_parts,
};
use super::*;

/// A template as (module, entity).
pub(super) type Template = (&'static str, &'static str);

pub(super) const AMULET: Template = ("Splice.Amulet", "Amulet");
pub(super) const LOCKED_AMULET: Template = ("Splice.Amulet", "LockedAmulet");
pub(super) const AMULET_EVENT_LOG: Template = ("Splice.AmuletEventLog", "AmuletEventLog");
pub(super) const AMULET_ALLOCATION: Template = ("Splice.AmuletAllocation", "AmuletAllocation");
pub(super) const AMULET_RULES: Template = ("Splice.AmuletRules", "AmuletRules");
pub(super) const CC_PREAPPROVAL: Template = ("Splice.AmuletRules", "TransferPreapproval");
pub(super) const EXTERNAL_AMULET_RULES: Template = (
    "Splice.ExternalPartyAmuletRules",
    "ExternalPartyAmuletRules",
);
pub(super) const TRANSFER_FACTORY: Template =
    ("Splice.Api.Token.TransferInstructionV1", "TransferFactory");
pub(super) const ALLOCATION_FACTORY_API: Template = (
    "Splice.Api.Token.AllocationInstructionV1",
    "AllocationFactory",
);
pub(super) const HOLDING: Template = ("Utility.Registry.Holding.V0.Holding", "Holding");
pub(super) const REGISTRY_ALLOCATION_FACTORY: Template = (
    "Utility.Registry.App.V0.Service.AllocationFactory",
    "AllocationFactory",
);
pub(super) const TRANSFER_RULE: Template = ("Utility.Registry.V0.Rule.Transfer", "TransferRule");
pub(super) const EXECUTED_TRANSFER: Template =
    ("Utility.Registry.V0.Holding.Transfer", "ExecutedTransfer");
pub(super) const LEG_ALLOCATION: Template =
    ("Utility.Registry.V0.Holding.Allocation", "DvpLegAllocation");
pub(super) const CREDENTIAL: Template = ("Utility.Credential.V0.Credential", "Credential");
pub(super) const USER_SERVICE: Template = ("Utility.Settlement.App.V1.Service.User", "UserService");
pub(super) const DVP_PROPOSAL: Template = ("Utility.Settlement.App.V1.Model.Dvp", "DvpProposal");
pub(super) const DVP: Template = ("Utility.Settlement.App.V1.Model.Dvp", "Dvp");
pub(super) const MULTICALL: Template = ("MultiCall", "MultiCall");
pub(super) const AMULET_TRANSFER_INSTRUCTION: Template = (
    "Splice.AmuletTransferInstruction",
    "AmuletTransferInstruction",
);
pub(super) const TRANSFER_OFFER: Template =
    ("Utility.Registry.App.V0.Model.Transfer", "TransferOffer");

/// The activity markers and reward coupons a CC payment may create on the way.
const REWARD_RECORDS: [Template; 7] = [
    ("Splice.Amulet", "FeaturedAppActivityMarker"),
    ("Splice.Amulet", "AppRewardCoupon"),
    ("Splice.Amulet", "ValidatorRewardCoupon"),
    ("Splice.Amulet", "SvRewardCoupon"),
    ("Splice.Amulet", "RewardCouponV2"),
    ("Splice.ValidatorLicense", "ValidatorFaucetCoupon"),
    ("Splice.ValidatorLicense", "ValidatorLivenessActivityRecord"),
];

/// An exercise that may appear: its choice, on `template` when given, and consuming or not
/// when given.
pub(super) struct Choice {
    pub(super) choice: &'static str,
    pub(super) template: Option<Template>,
    pub(super) consuming: Option<bool>,
}

const fn on(choice: &'static str, template: Template, consuming: bool) -> Choice {
    Choice {
        choice,
        template: Some(template),
        consuming: Some(consuming),
    }
}

const fn any_template(choice: &'static str, consuming: bool) -> Choice {
    Choice {
        choice,
        template: None,
        consuming: Some(consuming),
    }
}

const fn any_consuming(choice: &'static str, template: Template) -> Choice {
    Choice {
        choice,
        template: Some(template),
        consuming: None,
    }
}

impl Choice {
    fn allows(&self, e: &Exercise) -> bool {
        e.choice_id == self.choice
            && self
                .template
                .is_none_or(|(m, n)| is_template(e.template_id.as_ref(), m, n))
            && self.consuming.is_none_or(|c| e.consuming == c)
    }
}

/// The nodes that may appear below a root.
pub(super) struct Below {
    pub(super) choices: &'static [Choice],
    pub(super) creates: &'static [Template],
    /// Extra created templates: [`REWARD_RECORDS`] when true.
    pub(super) reward_records: bool,
    pub(super) fetches: bool,
    /// When true, no contract created below the root is consumed below it again (an
    /// `Archive` or any other consuming choice): a coin created and archived in the same
    /// transaction is burned, not transferred.
    pub(super) keeps_creates: bool,
}

impl Below {
    fn creates(&self, c: &Create) -> bool {
        let t = c.template_id.as_ref();
        let records: &[Template] = if self.reward_records {
            &REWARD_RECORDS
        } else {
            &[]
        };
        self.creates
            .iter()
            .chain(records)
            .any(|(m, n)| is_template(t, m, n))
    }
}

/// Below a CC transfer: the preapproval send, the amulet transfer, its inputs archived, the
/// change and payment created, and the holdings-change event.
pub(super) const CC_TRANSFER: Below = Below {
    choices: &[
        any_consuming("TransferPreapproval_SendV2", CC_PREAPPROVAL),
        any_consuming("TransferPreapproval_Send", CC_PREAPPROVAL),
        on("AmuletRules_Transfer", AMULET_RULES, false),
        on("Archive", AMULET, true),
        on("Archive", AMULET_EVENT_LOG, true),
        any_template("EventLog_HoldingsChange", false),
    ],
    creates: &[AMULET, AMULET_EVENT_LOG],
    reward_records: true,
    fetches: true,
    keeps_creates: false,
};

/// Below a CC split or merge (`AmuletRules_Transfer` to oneself).
pub(super) const CC_SPLIT: Below = Below {
    choices: &[
        on("Archive", AMULET, true),
        any_template("EventLog_HoldingsChange", false),
    ],
    creates: &[AMULET],
    reward_records: true,
    fetches: true,
    keeps_creates: false,
};

/// Below a registry token transfer: the direct or internal transfer, holdings archived and
/// created, a receipt, a credential read and an activity marker.
pub(super) const REGISTRY_TRANSFER: Below = Below {
    choices: &[
        on("TransferRule_DirectTransfer", TRANSFER_RULE, false),
        on(
            "AllocationFactory_TransferInternal",
            REGISTRY_ALLOCATION_FACTORY,
            false,
        ),
        on("Archive", HOLDING, true),
        any_template("EventLog_HoldingsChange", false),
        on("Credential_Get", CREDENTIAL, false),
        any_template("FeaturedAppRight_CreateActivityMarker", false),
    ],
    creates: &[
        HOLDING,
        EXECUTED_TRANSFER,
        ("Splice.Amulet", "FeaturedAppActivityMarker"),
    ],
    reward_records: false,
    fetches: true,
    keeps_creates: false,
};

/// Below a registry token transfer to oneself on the registry's allocation factory: what
/// [`REGISTRY_TRANSFER`] allows, keeping every holding it creates.
pub(super) const REGISTRY_SELF_TRANSFER: Below = Below {
    keeps_creates: true,
    ..REGISTRY_TRANSFER
};

/// Below a CC transfer offered to a receiver without a preapproval: the inputs archived, the
/// amount locked, the change and the transfer instruction created, and the holdings-change
/// event. No send and no reward, and every contract created is kept.
pub(super) const CC_TRANSFER_OFFER: Below = Below {
    choices: &[
        on("Archive", AMULET, true),
        any_template("EventLog_HoldingsChange", false),
    ],
    creates: &[AMULET, LOCKED_AMULET, AMULET_TRANSFER_INSTRUCTION],
    reward_records: false,
    fetches: true,
    keeps_creates: true,
};

/// Below a CC transfer to oneself on the token standard: the inputs archived, the sender's
/// new coins created and kept, and the holdings-change event. No send and no reward.
pub(super) const CC_SELF_TRANSFER: Below = Below {
    choices: &[
        on("Archive", AMULET, true),
        any_template("EventLog_HoldingsChange", false),
    ],
    creates: &[AMULET],
    reward_records: false,
    fetches: true,
    keeps_creates: true,
};

/// Below a registry token transfer offered to a receiver without a preapproval: the
/// allocation factory's internal transfer, the inputs archived, the amount locked, the change
/// and the transfer offer created and kept, and a credential read.
pub(super) const REGISTRY_TRANSFER_OFFER: Below = Below {
    choices: &[
        on(
            "AllocationFactory_TransferInternal",
            REGISTRY_ALLOCATION_FACTORY,
            false,
        ),
        on("Archive", HOLDING, true),
        any_template("EventLog_HoldingsChange", false),
        on("Credential_Get", CREDENTIAL, false),
    ],
    creates: &[HOLDING, TRANSFER_OFFER],
    reward_records: false,
    fetches: true,
    keeps_creates: true,
};

/// Below an allocation of a DvP leg, of a registry token or of CC.
pub(super) const ALLOCATION: Below = Below {
    choices: &[
        on(
            "AllocationFactory_AllocateInternal",
            REGISTRY_ALLOCATION_FACTORY,
            false,
        ),
        on("AmuletRules_Transfer", AMULET_RULES, false),
        on("Archive", HOLDING, true),
        on("Archive", AMULET, true),
        on("Archive", AMULET_EVENT_LOG, true),
        any_template("EventLog_HoldingsChange", false),
        on("Credential_Get", CREDENTIAL, false),
    ],
    creates: &[
        HOLDING,
        LEG_ALLOCATION,
        AMULET,
        LOCKED_AMULET,
        AMULET_ALLOCATION,
        AMULET_EVENT_LOG,
    ],
    reward_records: true,
    fetches: true,
    keeps_creates: false,
};

/// Every node below `children` is one `below` allows; `what` names the part in a refusal.
pub(super) fn check_below(
    children: &[String],
    nodes: &NodesDict<'_>,
    below: &Below,
    what: &str,
) -> Result<(), String> {
    let all = descendants(children, nodes)?;
    if below.keeps_creates {
        let created: Vec<&str> = all
            .iter()
            .filter_map(|(_, node)| match node {
                NodeType::Create(c) => Some(c.contract_id.as_str()),
                _ => None,
            })
            .collect();
        for (id, node) in &all {
            if let NodeType::Exercise(e) = node
                && e.consuming
                && created.contains(&e.contract_id.as_str())
            {
                return Err(format!(
                    "node {id}: {} consumes a contract created in {what}",
                    exercise_name(e)
                ));
            }
        }
    }
    for (id, node) in all {
        match node {
            NodeType::Exercise(e) if below.choices.iter().any(|c| c.allows(e)) => {}
            NodeType::Exercise(e) => {
                return Err(format!(
                    "node {id}: unexpected {} in {what}",
                    exercise_name(e)
                ));
            }
            NodeType::Create(c) if below.creates(c) => {}
            NodeType::Create(c) => {
                return Err(format!(
                    "node {id}: unexpected Create of {} in {what}",
                    template_name(c.template_id.as_ref())
                ));
            }
            NodeType::Fetch(_) if below.fetches => {}
            NodeType::Fetch(f) => {
                return Err(format!(
                    "node {id}: unexpected Fetch of {} in {what}",
                    template_name(f.template_id.as_ref())
                ));
            }
            NodeType::QueryByKey(_) => {
                return Err(format!("node {id}: unexpected lookup by key in {what}"));
            }
            NodeType::Rollback(_) => {
                return Err(format!("node {id}: unexpected rollback in {what}"));
            }
        }
    }
    Ok(())
}

/// The root of a transaction that is one exercise of `choice` on `template` by `party` alone,
/// with the agent alone in `act_as`; the nodes, for the checks below the root.
pub(super) fn single_root<'a>(
    prepared: &'a PreparedTransaction,
    party: &str,
    template: Template,
    choice: &str,
) -> Result<(&'a Exercise, NodesDict<'a>), String> {
    let (tx, _, submitter) = tx_parts(prepared)?;
    super::cc::only_submitter(submitter, party)?;
    let nodes = build_nodes_dict(tx);
    let root = single_root_exercise(tx, &nodes)?;
    if root.choice_id != choice || !is_template(root.template_id.as_ref(), template.0, template.1) {
        return Err(format!(
            "the root is {}, not {choice} on {}.{}",
            exercise_name(root),
            template.0,
            template.1
        ));
    }
    only_acting(root, party)?;
    Ok((root, nodes))
}

/// The exercises below `children` of `choice`, in tree order.
pub(super) fn exercises_below<'a>(
    children: &[String],
    nodes: &NodesDict<'a>,
    choice: &str,
) -> Result<Vec<&'a Exercise>, String> {
    Ok(descendants(children, nodes)?
        .into_iter()
        .filter_map(|(_, node)| match node {
            NodeType::Exercise(e) if e.choice_id == choice => Some(e),
            _ => None,
        })
        .collect())
}

/// The creates below `children` of `template`, in tree order.
pub(super) fn creates_below<'a>(
    children: &[String],
    nodes: &NodesDict<'a>,
    template: Template,
) -> Result<Vec<&'a Create>, String> {
    Ok(descendants(children, nodes)?
        .into_iter()
        .filter_map(|(_, node)| match node {
            NodeType::Create(c) if is_template(c.template_id.as_ref(), template.0, template.1) => {
                Some(c)
            }
            _ => None,
        })
        .collect())
}

/// Every template this file names, the allowlists' included.
#[cfg(test)]
pub(super) fn named_templates() -> Vec<Template> {
    let allowlists = [
        &CC_TRANSFER,
        &CC_SPLIT,
        &REGISTRY_TRANSFER,
        &REGISTRY_SELF_TRANSFER,
        &CC_TRANSFER_OFFER,
        &CC_SELF_TRANSFER,
        &REGISTRY_TRANSFER_OFFER,
        &ALLOCATION,
    ];
    let mut all = vec![
        AMULET,
        LOCKED_AMULET,
        AMULET_EVENT_LOG,
        AMULET_ALLOCATION,
        AMULET_RULES,
        CC_PREAPPROVAL,
        EXTERNAL_AMULET_RULES,
        TRANSFER_FACTORY,
        ALLOCATION_FACTORY_API,
        HOLDING,
        REGISTRY_ALLOCATION_FACTORY,
        TRANSFER_RULE,
        EXECUTED_TRANSFER,
        LEG_ALLOCATION,
        CREDENTIAL,
        USER_SERVICE,
        DVP_PROPOSAL,
        DVP,
        MULTICALL,
        AMULET_TRANSFER_INSTRUCTION,
        TRANSFER_OFFER,
    ];
    all.extend(REWARD_RECORDS);
    for below in allowlists {
        all.extend(below.creates.iter().copied());
        all.extend(below.choices.iter().filter_map(|c| c.template));
    }
    all
}
