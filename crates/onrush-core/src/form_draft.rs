//! A multi-step form saved in a private, versioned resource column.
//! The application chooses the fields and validates each transition.
use crate::{Error, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// A draft starts at step 1. Store only data the user may save.
/// Use a resource's lock version to reject a stale tab on every update.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormDraft<T, const STEPS: u16> {
    step: u16,
    data: T,
}

impl<T, const STEPS: u16> FormDraft<T, STEPS> {
    /// Start with the app's initial form data.
    pub fn new(data: T) -> Self {
        const { assert!(STEPS > 0, "a form needs at least one step") };
        Self { step: 1, data }
    }

    /// The next step the server expects.
    pub fn step(&self) -> u16 {
        self.step
    }

    /// Read the saved values to render the form.
    pub fn data(&self) -> &T {
        &self.data
    }

    fn expect_step(&self, step: u16) -> Result<()> {
        if step != self.step || !(1..=STEPS).contains(&step) {
            return Err(Error::conflict("This form has moved to another step."));
        }
        Ok(())
    }

    /// Keep the previous values and step if validation fails. The callback
    /// returns the complete new state so an edit cannot partially apply.
    pub fn advance(&mut self, step: u16, validate: impl FnOnce(&T) -> Result<T>) -> Result<()> {
        self.expect_step(step)?;
        if step == STEPS {
            return Err(Error::invalid("Finish the last step."));
        }
        self.data = validate(&self.data)?;
        self.step += 1;
        Ok(())
    }

    /// Return to the previous step, keeping the values for editing.
    pub fn back(&mut self, step: u16) -> Result<()> {
        self.expect_step(step)?;
        if step == 1 {
            return Err(Error::invalid("Already at the first step."));
        }
        self.step -= 1;
        Ok(())
    }

    /// Recheck the whole form before consuming the draft. The caller commits
    /// the result and removes the saved draft in the same transaction.
    pub fn finish<U>(self, validate: impl FnOnce(T) -> Result<U>) -> Result<U> {
        self.expect_step(STEPS)?;
        validate(self.data)
    }

    /// Encode the server's state for a private database column.
    pub fn encode(&self) -> Result<String>
    where
        T: Serialize,
    {
        serde_json::to_string(self).map_err(Error::internal)
    }

    /// Decode a stored draft. Never trust a client to supply this string.
    pub fn resume(stored: &str) -> Result<Self>
    where
        T: DeserializeOwned,
    {
        let draft: Self = serde_json::from_str(stored).map_err(Error::internal)?;
        draft.expect_step(draft.step)?;
        Ok(draft)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_valid_steps_change_the_saved_values() {
        type Draft = FormDraft<i32, 3>;
        let mut d = Draft::new(1);
        assert!(d.back(1).is_err());
        assert!(d.advance(2, |_| Ok(2)).is_err());
        assert!(d.advance(1, |_| Err(Error::invalid("required"))).is_err());
        assert_eq!((d.step(), *d.data()), (1, 1));
        d.advance(1, |_| Ok(2)).unwrap();
        let saved = d.encode().unwrap();
        assert!(d.finish(Ok).is_err());
        let mut d = Draft::resume(&saved).unwrap();
        d.back(2).unwrap();
        d.advance(1, |v| Ok(v + 1)).unwrap();
        d.advance(2, |v| Ok(v + 1)).unwrap();
        assert!(d.advance(3, |_| Ok(5)).is_err());
        assert_eq!(d.finish(Ok).unwrap(), 4);
        assert!(Draft::resume(r#"{"step":0,"data":1}"#).is_err());
    }
}
