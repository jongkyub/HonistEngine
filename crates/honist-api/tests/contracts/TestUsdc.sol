// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

/// @notice Stands in for USDC in the checkout page tests: an ERC-20 with 6 decimals, an EIP-2612
/// permit, and USDC's `paused()`, `isBlacklisted(address)`, and `version()`, with switches a test
/// flips. A paused token or a blacklisted caller, sender, or receiver refuses every transfer and
/// approval, as USDC does.
contract TestUsdc {
    bytes32 private constant DOMAIN_TYPEHASH =
        keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    bytes32 private constant PERMIT_TYPEHASH =
        keccak256("Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)");

    string public name;
    string public symbol;
    string public version;
    uint8 public constant decimals = 6;
    /// The name the permit domain is built from: `name` until a test sets it apart.
    string public domainName;
    bool public paused;
    mapping(address => bool) public isBlacklisted;
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    mapping(address => uint256) public nonces;

    event Transfer(address indexed from, address indexed to, uint256 value);
    event Approval(address indexed owner, address indexed spender, uint256 value);

    constructor(string memory name_, string memory symbol_, string memory version_) {
        name = name_;
        symbol = symbol_;
        version = version_;
        domainName = name_;
    }

    function DOMAIN_SEPARATOR() public view returns (bytes32) {
        return keccak256(
            abi.encode(
                DOMAIN_TYPEHASH, keccak256(bytes(domainName)), keccak256(bytes(version)), block.chainid, address(this)
            )
        );
    }

    function mint(address to, uint256 value) external {
        balanceOf[to] += value;
        emit Transfer(address(0), to, value);
    }

    function setPaused(bool value) external {
        paused = value;
    }

    function setBlacklisted(address account, bool value) external {
        isBlacklisted[account] = value;
    }

    function setDomainName(string calldata value) external {
        domainName = value;
    }

    function approve(address spender, uint256 value) external returns (bool) {
        _allowed(msg.sender, spender);
        allowance[msg.sender][spender] = value;
        emit Approval(msg.sender, spender, value);
        return true;
    }

    function transferFrom(address from, address to, uint256 value) external returns (bool) {
        _allowed(from, to);
        require(!isBlacklisted[msg.sender], "blacklisted");
        require(allowance[from][msg.sender] >= value, "allowance");
        require(balanceOf[from] >= value, "balance");
        allowance[from][msg.sender] -= value;
        balanceOf[from] -= value;
        balanceOf[to] += value;
        emit Transfer(from, to, value);
        return true;
    }

    function permit(address owner, address spender, uint256 value, uint256 deadline, uint8 v, bytes32 r, bytes32 s)
        external
    {
        _allowed(owner, spender);
        require(block.timestamp <= deadline, "permit expired");
        bytes32 permitHash = keccak256(abi.encode(PERMIT_TYPEHASH, owner, spender, value, nonces[owner]++, deadline));
        bytes32 digest = keccak256(abi.encodePacked("\x19\x01", DOMAIN_SEPARATOR(), permitHash));
        address signer = ecrecover(digest, v, r, s);
        require(signer != address(0) && signer == owner, "permit signature");
        allowance[owner][spender] = value;
        emit Approval(owner, spender, value);
    }

    function _allowed(address a, address b) private view {
        require(!paused, "paused");
        require(!isBlacklisted[a] && !isBlacklisted[b], "blacklisted");
    }
}
