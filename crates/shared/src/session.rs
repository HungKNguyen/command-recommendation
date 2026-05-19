use uuid::Uuid;

/// Generate a unique session ID for a shell session.
///
/// Each shell startup should call this once to create a session ID
/// that is included in every CaptureCommand message. This ensures
/// Markov transition tracking is scoped to individual sessions.
pub fn generate_session_id() -> String {
    Uuid::new_v4().to_string()
}

/// Validate that a session ID is non-empty and well-formed.
pub fn validate_session_id(session_id: &str) -> Result<(), SessionError> {
    if session_id.is_empty() {
        return Err(SessionError::Empty);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session ID must not be empty")]
    Empty,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_generate_session_id_is_uuid_v4() {
        let id = generate_session_id();
        // UUID v4 format: 8-4-4-4-12 hex digits
        let parsed = Uuid::parse_str(&id);
        assert!(parsed.is_ok(), "should be valid UUID: {id}");
        assert_eq!(parsed.unwrap().get_version_num(), 4);
    }

    #[test]
    fn test_generate_session_id_unique() {
        let ids: HashSet<String> = (0..100).map(|_| generate_session_id()).collect();
        assert_eq!(ids.len(), 100, "all session IDs should be unique");
    }

    #[test]
    fn test_validate_session_id_ok() {
        assert!(validate_session_id("sess-123").is_ok());
        assert!(validate_session_id(&generate_session_id()).is_ok());
    }

    #[test]
    fn test_validate_session_id_empty() {
        assert!(validate_session_id("").is_err());
    }
}
