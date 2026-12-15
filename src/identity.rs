//! Who is making a cache request.
//!
//! Identity here is authentication- and authorization-shaped, not session
//! shaped: a principal with roles under one tenant. The tenant is the part the
//! cache machinery actually keys on — [`crate::frame_tenant_key`] frames it into
//! every stored key, so a cross-tenant read cannot find another tenant's entry.

/// The caller's identity, evaluated by the policy.
///
/// Deliberately plain strings: the crate has no opinion on identity plumbing,
/// it only needs comparison and keying material.
#[derive(Debug, Clone)]
pub struct IdentityContext {
    /// The authenticated principal, or empty for anonymous.
    pub principal: String,
    /// Role names the policy may match against.
    pub roles: Vec<String>,
    /// Tenant the entry space belongs to; framed into every key by
    /// [`crate::frame_tenant_key`].
    pub tenant: String,
}

impl IdentityContext {
    /// Builds an identity. There is no Default on purpose: an identity that
    /// silently defaulted to nothing would mis-authorize every request.
    pub fn new(principal: String, roles: Vec<String>, tenant: String) -> Self {
        IdentityContext {
            principal,
            roles,
            tenant,
        }
    }

    /// An identity with no principal, no roles and no tenant.
    ///
    /// Policies that require authentication reject operations carrying this.
    pub fn anonymous() -> Self {
        IdentityContext {
            principal: String::new(),
            roles: Vec::new(),
            tenant: String::new(),
        }
    }

    /// Whether a principal is present. An empty principal means anonymous;
    /// policies gate on this rather than on string equality.
    pub fn is_authenticated(&self) -> bool {
        !self.principal.is_empty()
    }
}

/// Per-request context supplied by the application.
///
/// Carries the caller identity and an optional TTL that flows to the data
/// plane. Build once per logical request and pass to `CacheManager`
/// operations. Construct with [`CacheContext::new`] or the
/// [`CacheContext::anonymous`] default, then refine with the builder methods.
#[derive(Debug, Clone)]
pub struct CacheContext {
    identity: IdentityContext,
    ttl: Option<std::time::Duration>,
}

impl CacheContext {
    /// Wraps an identity; the context starts with no per-request TTL.
    pub fn new(identity: IdentityContext) -> Self {
        CacheContext {
            identity,
            ttl: None,
        }
    }

    /// The no-identity context; also the `Default`.
    pub fn anonymous() -> Self {
        CacheContext {
            identity: IdentityContext::anonymous(),
            ttl: None,
        }
    }

    /// Sets the per-request TTL written through to the data plane at commit.
    pub fn with_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// The identity carried by this request.
    pub fn identity(&self) -> &IdentityContext {
        &self.identity
    }

    /// The per-request TTL, if set.
    pub fn ttl(&self) -> Option<std::time::Duration> {
        self.ttl
    }

    /// Whether the carried identity has a principal.
    pub fn is_authenticated(&self) -> bool {
        self.identity.is_authenticated()
    }
}

impl Default for CacheContext {
    fn default() -> Self {
        CacheContext::anonymous()
    }
}

impl From<IdentityContext> for CacheContext {
    fn from(identity: IdentityContext) -> Self {
        CacheContext::new(identity)
    }
}
