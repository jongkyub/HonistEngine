#!/usr/bin/env bash
# Builds checkout.json from checkout.inputs.json. Every hash, encoding, and signature comes from `cast`,
# never from forge or the contract or engine code, so both test suites check against a third tool.
# jq only reads the inputs and writes the JSON text. It also builds checkout-page.json, the checkout
# page's call data and reads, in a file of its own: the Rust vector tests refuse unknown fields in
# checkout.json.
#
# Usage: test-vectors/generate.sh   (from any directory; rerunning it must give byte-identical files)
#
# Each digest is computed twice and the script stops when the two disagree: once by hand from
# `cast abi-encode` and `cast keccak` as EIP-712 spells it out, and once by `cast wallet sign --data`,
# which builds the EIP-712 hash from a typed-data JSON on its own.
set -euo pipefail

cd "$(dirname "$0")"
INPUTS=checkout.inputs.json
OUTPUT=checkout.json
PAGE_OUTPUT=checkout-page.json
# mktemp creates the file readable by its owner only; the committed file is readable by everyone.
OUTPUT_MODE=0644

EIP712_DOMAIN_TYPE="EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"
EIP712_PREFIX=0x1901

fail() {
    echo "error: $*" >&2
    exit 1
}
input() { jq -r "$1" "$INPUTS"; }

KEY=$(input .signer_private_key)
SIGNER=$(cast wallet address --private-key "$KEY")
DOMAIN_NAME=$(input .domain.name)
DOMAIN_VERSION=$(input .domain.version)
CHAIN_ID=$(input .domain.chain_id)
CHECKOUT=$(input .domain.verifying_contract)
ORDER_TYPE=$(input .order_terms_type)
RETIRE_TYPE=$(input .retire_type)
CHECK_TYPE=$(input .receiver_check_type)
CHECK_LIFETIME=$(input .receiver_check_lifetime)

DOMAIN_TYPE_HASH=$(cast keccak "$EIP712_DOMAIN_TYPE")
ORDER_TYPE_HASH=$(cast keccak "$ORDER_TYPE")
RETIRE_TYPE_HASH=$(cast keccak "$RETIRE_TYPE")
CHECK_TYPE_HASH=$(cast keccak "$CHECK_TYPE")
HASHED_NAME=$(cast keccak "$DOMAIN_NAME")
HASHED_VERSION=$(cast keccak "$DOMAIN_VERSION")

# "Name(type1 name1,type2 name2)" -> {"name": "Name", "fields": [{"name": "name1", "type": "type1"}, ...]}
parse_type() {
    jq -n --arg t "$1" '$t | capture("^(?<name>[A-Za-z0-9_]+)\\((?<fields>.*)\\)$")
        | {name, fields: (.fields | split(",") | map(split(" ") | {name: .[1], type: .[0]}))}'
}
DOMAIN_TYPE_JSON=$(parse_type "$EIP712_DOMAIN_TYPE")
ORDER_TYPE_JSON=$(parse_type "$ORDER_TYPE")
RETIRE_TYPE_JSON=$(parse_type "$RETIRE_TYPE")
CHECK_TYPE_JSON=$(parse_type "$CHECK_TYPE")

domain_separator() { # chain_id verifying_contract
    cast keccak "$(cast abi-encode 'f(bytes32,bytes32,bytes32,uint256,address)' \
        "$DOMAIN_TYPE_HASH" "$HASHED_NAME" "$HASHED_VERSION" "$1" "$2")"
}
order_struct_hash() { # order_id token amount receiver deadline
    cast keccak "$(cast abi-encode 'f(bytes32,bytes16,address,uint256,address,uint64)' "$ORDER_TYPE_HASH" "$@")"
}
retire_struct_hash() { # checkout
    cast keccak "$(cast abi-encode 'f(bytes32,address)' "$RETIRE_TYPE_HASH" "$1")"
}
receiver_check_struct_hash() { # order_id receiver checked_at
    cast keccak "$(cast abi-encode 'f(bytes32,bytes16,address,uint64)' "$CHECK_TYPE_HASH" "$@")"
}
typed_digest() { # domain_separator struct_hash
    cast keccak "$(cast concat-hex "$EIP712_PREFIX" "$1" "$2")"
}
sign_digest() { cast wallet sign --no-hash --private-key "$KEY" "$1"; }
recovers_signer() { # digest signature
    cast wallet verify --address "$SIGNER" --no-hash "$1" "$2" >/dev/null 2>&1
}

# Signs the typed-data JSON form and checks that cast's own EIP-712 hashing gives the same signature.
check_typed_data() { # primary_type_json chain_id verifying_contract message_json expected_signature
    local typed
    typed=$(jq -n --argjson domain_type "$DOMAIN_TYPE_JSON" --argjson primary "$1" \
        --arg name "$DOMAIN_NAME" --arg version "$DOMAIN_VERSION" --arg chain "$2" --arg contract "$3" \
        --argjson message "$4" '{
            types: {EIP712Domain: $domain_type.fields, ($primary.name): $primary.fields},
            primaryType: $primary.name,
            domain: {name: $name, version: $version, chainId: ($chain | tonumber), verifyingContract: $contract},
            message: $message
        }')
    local typed_signature
    typed_signature=$(cast wallet sign --data "$typed" --private-key "$KEY")
    [ "$typed_signature" = "$5" ] || fail "typed-data signature differs from the hand-built digest's for $4"
}

uuid_to_bytes16() {
    local hex=${1//-/}
    [[ $hex =~ ^[0-9a-f]{32}$ ]] || fail "uuid $1 is not 32 lowercase hex digits with dashes"
    echo "0x$hex"
}

DOMAIN_SEPARATOR=$(domain_separator "$CHAIN_ID" "$CHECKOUT")

# Order id round trip: uuid -> bytes16 -> 32-byte word -> bytes16 -> uuid.
ORDER_IDS='[]'
while read -r uuid; do
    id=$(uuid_to_bytes16 "$uuid")
    word=$(cast abi-encode 'f(bytes16)' "$id")
    back=$(cast abi-decode 'f()(bytes16)' "$word")
    [ "$back" = "$id" ] || fail "bytes16 round trip of $uuid gave $back"
    hex=${back#0x}
    [ "${hex:0:8}-${hex:8:4}-${hex:12:4}-${hex:16:4}-${hex:20:12}" = "$uuid" ] || fail "uuid round trip of $uuid"
    ORDER_IDS=$(jq -c --arg uuid "$uuid" --arg id "$id" --arg word "$word" \
        '. + [{uuid: $uuid, bytes16: $id, word: $word}]' <<<"$ORDER_IDS")
done < <(input '.uuids[]')

ORDERS='[]'
while read -r order; do
    name=$(jq -r .name <<<"$order")
    uuid=$(jq -r .uuid <<<"$order")
    token=$(jq -r .token <<<"$order")
    amount=$(jq -r .amount <<<"$order")
    receiver=$(jq -r .receiver <<<"$order")
    deadline=$(jq -r .deadline <<<"$order")
    id=$(uuid_to_bytes16 "$uuid")
    struct_hash=$(order_struct_hash "$id" "$token" "$amount" "$receiver" "$deadline")
    digest=$(typed_digest "$DOMAIN_SEPARATOR" "$struct_hash")
    signature=$(sign_digest "$digest")
    recovers_signer "$digest" "$signature" || fail "order $name signature does not recover the signer"
    message=$(jq -nc --arg orderId "$id" --arg token "$token" --arg amount "$amount" --arg receiver "$receiver" \
        --arg deadline "$deadline" '{orderId: $orderId, token: $token, amount: $amount, receiver: $receiver,
        deadline: $deadline}')
    check_typed_data "$ORDER_TYPE_JSON" "$CHAIN_ID" "$CHECKOUT" "$message" "$signature"
    ORDERS=$(jq -c --arg name "$name" --arg uuid "$uuid" --arg id "$id" --arg token "$token" --arg amount "$amount" \
        --arg receiver "$receiver" --arg deadline "$deadline" --arg struct_hash "$struct_hash" --arg digest "$digest" \
        --arg signature "$signature" '. + [{name: $name, uuid: $uuid, order_id: $id, token: $token, amount: $amount,
        receiver: $receiver, deadline: $deadline, struct_hash: $struct_hash, digest: $digest,
        signature: $signature}]' <<<"$ORDERS")
done < <(jq -c '.orders[]' "$INPUTS")

order_field() { jq -r --arg name "$1" --arg field "$2" '.[] | select(.name == $name) | .[$field]' <<<"$ORDERS"; }

# One OrderPaid log for the payer and order named in the inputs, as the contract at CHECKOUT emits it.
LOG_ORDER=$(input .order_paid_log.order)
LOG_PAYER=$(input .order_paid_log.payer)
LOG_LINES=$(cast abi-encode-event "$(input .order_paid_event)" "$(order_field "$LOG_ORDER" order_id)" "$LOG_PAYER" \
    "$(order_field "$LOG_ORDER" receiver)" "$(order_field "$LOG_ORDER" token)" "$(order_field "$LOG_ORDER" amount)" \
    "$(order_field "$LOG_ORDER" deadline)")
ORDER_PAID_LOG=$(jq -n --arg order "$LOG_ORDER" --arg emitter "$CHECKOUT" --arg payer "$LOG_PAYER" \
    --arg lines "$LOG_LINES" '($lines | split("\n") | map(capture("^\\[(?<key>[a-z0-9]+)\\]: (?<value>0x[0-9a-f]*)$"))) as $parts
    | {order: $order, emitter: $emitter, payer: $payer,
       topics: [$parts[] | select(.key | startswith("topic")) | .value],
       data: ($parts[] | select(.key == "data") | .value)}')

DEADLINE_CASES='[]'
while read -r case_json; do
    order=$(jq -r .order <<<"$case_json")
    DEADLINE_CASES=$(jq -c --argjson c "$case_json" --arg deadline "$(order_field "$order" deadline)" \
        '. + [{order: $c.order, deadline: $deadline, block_time: $c.block_time, pays: $c.pays}]' <<<"$DEADLINE_CASES")
done < <(jq -c '.deadline_cases[]' "$INPUTS")

RETIRE_STRUCT_HASH=$(retire_struct_hash "$CHECKOUT")
RETIRE_DIGEST=$(typed_digest "$DOMAIN_SEPARATOR" "$RETIRE_STRUCT_HASH")
RETIRE_SIGNATURE=$(sign_digest "$RETIRE_DIGEST")
recovers_signer "$RETIRE_DIGEST" "$RETIRE_SIGNATURE" || fail "retire signature does not recover the signer"
check_typed_data "$RETIRE_TYPE_JSON" "$CHAIN_ID" "$CHECKOUT" "$(jq -nc --arg c "$CHECKOUT" '{checkout: $c}')" \
    "$RETIRE_SIGNATURE"
RETIRED_TOPIC0=$(cast sig-event "$(input .retired_event)")

# Each receiver check takes its order's id and receiver, as the contract fills them from the terms it pays.
RECEIVER_CHECKS='[]'
while read -r check; do
    name=$(jq -r .name <<<"$check")
    order=$(jq -r .order <<<"$check")
    checked_at=$(jq -r .checked_at <<<"$check")
    id=$(order_field "$order" order_id)
    receiver=$(order_field "$order" receiver)
    [ -n "$id" ] || fail "receiver check $name names no order $order"
    struct_hash=$(receiver_check_struct_hash "$id" "$receiver" "$checked_at")
    digest=$(typed_digest "$DOMAIN_SEPARATOR" "$struct_hash")
    signature=$(sign_digest "$digest")
    recovers_signer "$digest" "$signature" || fail "receiver check $name signature does not recover the signer"
    message=$(jq -nc --arg orderId "$id" --arg receiver "$receiver" --arg checkedAt "$checked_at" \
        '{orderId: $orderId, receiver: $receiver, checkedAt: $checkedAt}')
    check_typed_data "$CHECK_TYPE_JSON" "$CHAIN_ID" "$CHECKOUT" "$message" "$signature"
    RECEIVER_CHECKS=$(jq -c --arg name "$name" --arg order "$order" --arg id "$id" --arg receiver "$receiver" \
        --arg checked_at "$checked_at" --arg struct_hash "$struct_hash" --arg digest "$digest" \
        --arg signature "$signature" '. + [{name: $name, order: $order, order_id: $id, receiver: $receiver,
        checked_at: $checked_at, struct_hash: $struct_hash, digest: $digest, signature: $signature}]' \
        <<<"$RECEIVER_CHECKS")
done < <(jq -c '.receiver_checks[]' "$INPUTS")

# Block times around one check's window, with whether the contract takes the payment.
WINDOW_CASES='[]'
while read -r case_json; do
    check=$(jq -r .check <<<"$case_json")
    checked_at=$(jq -r --arg name "$check" '.[] | select(.name == $name) | .checked_at' <<<"$RECEIVER_CHECKS")
    [ -n "$checked_at" ] || fail "window case names no receiver check $check"
    WINDOW_CASES=$(jq -c --argjson c "$case_json" --arg checked_at "$checked_at" \
        '. + [{check: $c.check, checked_at: $checked_at, block_time: $c.block_time, pays: $c.pays}]' <<<"$WINDOW_CASES")
done < <(jq -c '.receiver_check_window_cases[]' "$INPUTS")

# Each negative case keeps a signed order's signature but changes one input of its digest.
NEGATIVE_CASES='[]'
while read -r case_json; do
    name=$(jq -r .name <<<"$case_json")
    signed=$(jq -r .signed_order <<<"$case_json")
    chain=$(jq -r --arg d "$CHAIN_ID" '.chain_id // $d' <<<"$case_json")
    contract=$(jq -r --arg d "$CHECKOUT" '.verifying_contract // $d' <<<"$case_json")
    amount=$(jq -r --arg d "$(order_field "$signed" amount)" '.amount // $d' <<<"$case_json")
    id=$(order_field "$signed" order_id)
    token=$(order_field "$signed" token)
    receiver=$(order_field "$signed" receiver)
    deadline=$(order_field "$signed" deadline)
    signature=$(order_field "$signed" signature)
    digest=$(typed_digest "$(domain_separator "$chain" "$contract")" \
        "$(order_struct_hash "$id" "$token" "$amount" "$receiver" "$deadline")")
    [ "$digest" != "$(order_field "$signed" digest)" ] || fail "negative case $name has the signed order's digest"
    if recovers_signer "$digest" "$signature"; then fail "negative case $name recovers the signer"; fi
    NEGATIVE_CASES=$(jq -c --arg name "$name" --arg signed "$signed" --arg chain "$chain" --arg contract "$contract" \
        --arg id "$id" --arg token "$token" --arg amount "$amount" --arg receiver "$receiver" \
        --arg deadline "$deadline" --arg digest "$digest" --arg signature "$signature" '. + [{name: $name,
        signed_order: $signed, chain_id: $chain, verifying_contract: $contract, order_id: $id, token: $token,
        amount: $amount, receiver: $receiver, deadline: $deadline, digest: $digest, signature: $signature}]' \
        <<<"$NEGATIVE_CASES")
done < <(jq -c '.negative_cases[]' "$INPUTS")

# The checkout page's call data, its token reads, its keccak256, and its permit domain, for
# checkout-page/test, written to checkout-page.json. Each order of the inputs is paid three ways: the exact approval, the plain
# pay call, and the permit pay call with the inputs' permit signature. Both pay calls carry the receiver check the inputs
# name for the order (checkout_page.receiver_checks).
TERMS_TUPLE="(bytes16,address,uint256,address,uint64)"
PAGE_PAYER=$(input .checkout_page.payer)
PERMIT_V=$(input .checkout_page.permit_signature.v)
PERMIT_R=$(input .checkout_page.permit_signature.r)
PERMIT_S=$(input .checkout_page.permit_signature.s)
PAGE_CALLS='[]'
while read -r name; do
    terms="($(order_field "$name" order_id),$(order_field "$name" token),$(order_field "$name" amount),$(order_field "$name" receiver),$(order_field "$name" deadline))"
    signature=$(order_field "$name" signature)
    check=$(jq -r --arg name "$name" '.checkout_page.receiver_checks[$name]' "$INPUTS")
    checked_at=$(jq -r --arg check "$check" '.[] | select(.name == $check) | .checked_at' <<<"$RECEIVER_CHECKS")
    check_signature=$(jq -r --arg check "$check" '.[] | select(.name == $check) | .signature' <<<"$RECEIVER_CHECKS")
    [ -n "$checked_at" ] || fail "the page's order $name names no receiver check $check"
    PAGE_CALLS=$(jq -c --arg name "$name" --arg check "$check" \
        --arg approve "$(cast calldata 'approve(address,uint256)' "$CHECKOUT" "$(order_field "$name" amount)")" \
        --arg pay "$(cast calldata "pay($TERMS_TUPLE,bytes,uint64,bytes)" "$terms" "$signature" "$checked_at" \
            "$check_signature")" \
        --arg pay_with_permit "$(cast calldata "payWithPermit($TERMS_TUPLE,bytes,uint64,bytes,uint8,bytes32,bytes32)" \
            "$terms" "$signature" "$checked_at" "$check_signature" "$PERMIT_V" "$PERMIT_R" "$PERMIT_S")" \
        --arg paid_by "$(cast calldata 'paidBy(bytes16)' "$(order_field "$name" order_id)")" \
        '. + [{order: $name, receiver_check: $check, approve: $approve, pay: $pay, pay_with_permit: $pay_with_permit,
        paid_by: $paid_by}]' \
        <<<"$PAGE_CALLS")
done < <(jq -r '.[].name' <<<"$ORDERS")
PAGE_READS=$(jq -n \
    --arg paused "$(cast calldata 'paused()')" \
    --arg retired "$(cast calldata 'retired()')" \
    --arg is_blacklisted "$(cast calldata 'isBlacklisted(address)' "$PAGE_PAYER")" \
    --arg balance_of "$(cast calldata 'balanceOf(address)' "$PAGE_PAYER")" \
    --arg allowance "$(cast calldata 'allowance(address,address)' "$PAGE_PAYER" "$CHECKOUT")" \
    --arg nonces "$(cast calldata 'nonces(address)' "$PAGE_PAYER")" \
    --arg name "$(cast calldata 'name()')" \
    --arg version "$(cast calldata 'version()')" \
    --arg symbol "$(cast calldata 'symbol()')" \
    --arg domain_separator "$(cast calldata 'DOMAIN_SEPARATOR()')" \
    '{paused: $paused, retired: $retired, is_blacklisted: $is_blacklisted, balance_of: $balance_of,
      allowance: $allowance, nonces: $nonces, name: $name, version: $version, symbol: $symbol,
      domain_separator: $domain_separator}')

PAGE_KECCAK='[]'
while read -r case_json; do
    byte=$(jq -r .byte <<<"$case_json")
    length=$(jq -r .length <<<"$case_json")
    bytes="0x$(printf "%${length}s" "" | sed "s/ /$byte/g")"
    PAGE_KECCAK=$(jq -c --arg byte "$byte" --argjson length "$length" --arg hash "$(cast keccak "$bytes")" \
        '. + [{byte: $byte, length: $length, keccak256: $hash}]' <<<"$PAGE_KECCAK")
done < <(jq -c '.checkout_page.keccak_inputs[]' "$INPUTS")

PAGE_STRINGS='[]'
while read -r text; do
    PAGE_STRINGS=$(jq -c --arg text "$text" --arg encoded "$(cast abi-encode 'f(string)' "$text")" \
        '. + [{text: $text, encoded: $encoded}]' <<<"$PAGE_STRINGS")
done < <(input '.checkout_page.strings[]')

PERMIT_NAME=$(input .checkout_page.permit_domain.name)
PERMIT_VERSION=$(input .checkout_page.permit_domain.version)
PERMIT_CHAIN=$(input .checkout_page.permit_domain.chain_id)
PERMIT_TOKEN=$(input .checkout_page.permit_domain.token)
PERMIT_SEPARATOR=$(cast keccak "$(cast abi-encode 'f(bytes32,bytes32,bytes32,uint256,address)' "$DOMAIN_TYPE_HASH" \
    "$(cast keccak "$PERMIT_NAME")" "$(cast keccak "$PERMIT_VERSION")" "$PERMIT_CHAIN" "$PERMIT_TOKEN")")
# The separator Base Sepolia's USDC returned on 2026-11-26 (docs/checkout-contract.md, appendix), of
# which the doc keeps the first and last digits.
[[ $PERMIT_SEPARATOR == "$(input .checkout_page.permit_domain.measured_prefix)"*"$(input .checkout_page.permit_domain.measured_suffix)" ]] ||
    fail "the permit domain separator $PERMIT_SEPARATOR is not the one Base Sepolia's USDC returned"

CHECKOUT_PAGE=$(jq -n --arg checkout "$CHECKOUT" --arg payer "$PAGE_PAYER" --arg v "$PERMIT_V" --arg r "$PERMIT_R" \
    --arg s "$PERMIT_S" --argjson calls "$PAGE_CALLS" --argjson reads "$PAGE_READS" --argjson keccak "$PAGE_KECCAK" \
    --argjson strings "$PAGE_STRINGS" --arg permit_name "$PERMIT_NAME" --arg permit_version "$PERMIT_VERSION" \
    --arg permit_chain "$PERMIT_CHAIN" --arg permit_token "$PERMIT_TOKEN" --arg permit_separator "$PERMIT_SEPARATOR" '{
        checkout: $checkout, payer: $payer, permit_signature: {v: $v, r: $r, s: $s},
        calls: $calls, reads: $reads, keccak256: $keccak, strings: $strings,
        permit_domain: {name: $permit_name, version: $permit_version, chain_id: $permit_chain, token: $permit_token,
                        separator: $permit_separator}
    }')

TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
jq -n --arg key "$KEY" --arg signer "$SIGNER" \
    --arg domain_name "$DOMAIN_NAME" --arg domain_version "$DOMAIN_VERSION" --arg chain "$CHAIN_ID" \
    --arg checkout "$CHECKOUT" --arg domain_type "$EIP712_DOMAIN_TYPE" --arg domain_type_hash "$DOMAIN_TYPE_HASH" \
    --arg domain_separator "$DOMAIN_SEPARATOR" --arg order_type "$ORDER_TYPE" --arg order_type_hash "$ORDER_TYPE_HASH" \
    --argjson order_ids "$ORDER_IDS" --argjson orders "$ORDERS" --argjson order_paid_log "$ORDER_PAID_LOG" \
    --argjson deadline_cases "$DEADLINE_CASES" --arg retire_type "$RETIRE_TYPE" \
    --arg retire_type_hash "$RETIRE_TYPE_HASH" --arg retire_struct_hash "$RETIRE_STRUCT_HASH" \
    --arg retire_digest "$RETIRE_DIGEST" --arg retire_signature "$RETIRE_SIGNATURE" \
    --arg retired_topic0 "$RETIRED_TOPIC0" --argjson negative_cases "$NEGATIVE_CASES" \
    --arg check_type "$CHECK_TYPE" --arg check_type_hash "$CHECK_TYPE_HASH" --arg check_lifetime "$CHECK_LIFETIME" \
    --argjson receiver_checks "$RECEIVER_CHECKS" --argjson window_cases "$WINDOW_CASES" '{
        signer: {private_key: $key, address: $signer},
        domain: {name: $domain_name, version: $domain_version, chain_id: $chain, verifying_contract: $checkout,
                 type: $domain_type, type_hash: $domain_type_hash, separator: $domain_separator},
        order_terms: {type: $order_type, type_hash: $order_type_hash},
        order_ids: $order_ids,
        orders: $orders,
        order_paid_log: $order_paid_log,
        deadline_cases: $deadline_cases,
        retire: {type: $retire_type, type_hash: $retire_type_hash, checkout: $checkout,
                 struct_hash: $retire_struct_hash, digest: $retire_digest, signature: $retire_signature,
                 retired_topic0: $retired_topic0},
        receiver_check: {type: $check_type, type_hash: $check_type_hash, lifetime: $check_lifetime},
        receiver_checks: $receiver_checks,
        receiver_check_window_cases: $window_cases,
        negative_cases: $negative_cases
    }' >"$TMP"
chmod "$OUTPUT_MODE" "$TMP"
mv "$TMP" "$OUTPUT"
trap - EXIT
echo "wrote $(pwd)/$OUTPUT"

TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
jq . <<<"$CHECKOUT_PAGE" >"$TMP"
chmod "$OUTPUT_MODE" "$TMP"
mv "$TMP" "$PAGE_OUTPUT"
trap - EXIT
echo "wrote $(pwd)/$PAGE_OUTPUT"
