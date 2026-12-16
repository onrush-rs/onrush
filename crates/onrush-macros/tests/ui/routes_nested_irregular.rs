//! A parent whose path is not a regular plural must name its placeholder; the macro does not
//! guess a name that could mislead.

use onrush_web::Controller;

struct StaffController;
impl Controller for StaffController {
    fn base_path() -> &'static str {
        "/staff"
    }
}
struct NotesController;
impl Controller for NotesController {
    fn base_path() -> &'static str {
        "/notes"
    }
}

onrush_web::routes! {
    resources "/staff" => StaffController {
        resources "/notes" => NotesController;
    }
}

fn main() {}
