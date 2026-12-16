//! One empty `Controller` per model: every action keeps its `501` default.
//! The fixture exercises macro expansion and type-checking, not behaviour.

use onrush::prelude::*;

pub struct AccountsController;
impl Controller for AccountsController {
    fn base_path() -> &'static str {
        "/accounts"
    }
}

pub struct ArticlesController;
impl Controller for ArticlesController {
    fn base_path() -> &'static str {
        "/articles"
    }
}

pub struct AuthorsController;
impl Controller for AuthorsController {
    fn base_path() -> &'static str {
        "/authors"
    }
}

pub struct BookingsController;
impl Controller for BookingsController {
    fn base_path() -> &'static str {
        "/bookings"
    }
}

pub struct CategoriesController;
impl Controller for CategoriesController {
    fn base_path() -> &'static str {
        "/categories"
    }
}

pub struct CommentsController;
impl Controller for CommentsController {
    fn base_path() -> &'static str {
        "/comments"
    }
}

pub struct CustomersController;
impl Controller for CustomersController {
    fn base_path() -> &'static str {
        "/customers"
    }
}

pub struct DocumentsController;
impl Controller for DocumentsController {
    fn base_path() -> &'static str {
        "/documents"
    }
}

pub struct EventsController;
impl Controller for EventsController {
    fn base_path() -> &'static str {
        "/events"
    }
}

pub struct InvoicesController;
impl Controller for InvoicesController {
    fn base_path() -> &'static str {
        "/invoices"
    }
}

pub struct ItemsController;
impl Controller for ItemsController {
    fn base_path() -> &'static str {
        "/items"
    }
}

pub struct MessagesController;
impl Controller for MessagesController {
    fn base_path() -> &'static str {
        "/messages"
    }
}

pub struct NotificationsController;
impl Controller for NotificationsController {
    fn base_path() -> &'static str {
        "/notifications"
    }
}

pub struct OrdersController;
impl Controller for OrdersController {
    fn base_path() -> &'static str {
        "/orders"
    }
}

pub struct PaymentsController;
impl Controller for PaymentsController {
    fn base_path() -> &'static str {
        "/payments"
    }
}

pub struct ProductsController;
impl Controller for ProductsController {
    fn base_path() -> &'static str {
        "/products"
    }
}

pub struct ProjectsController;
impl Controller for ProjectsController {
    fn base_path() -> &'static str {
        "/projects"
    }
}

pub struct ReviewsController;
impl Controller for ReviewsController {
    fn base_path() -> &'static str {
        "/reviews"
    }
}

pub struct TasksController;
impl Controller for TasksController {
    fn base_path() -> &'static str {
        "/tasks"
    }
}

pub struct TicketsController;
impl Controller for TicketsController {
    fn base_path() -> &'static str {
        "/tickets"
    }
}
