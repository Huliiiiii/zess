use std::rc::Rc;

use zess_protocol::{
    ClientMessage,
    resource::{ResourceRequest, ResultLocations},
};

use super::{PageTransport, Pages, allocate_id};

pub(crate) struct ResultRequest {
    pub(crate) id: u64,
    transport: Rc<PageTransport>,
}

impl Drop for ResultRequest {
    fn drop(&mut self) {
        let request_id = self.id;
        let mut requests = self.transport.requests.borrow_mut();
        if let Some(index) = requests.iter().position(|message| matches!(
            message,
            ClientMessage::Resource { request: ResourceRequest::ResolveResults { request_id: id, .. } } if *id == request_id
        )) {
            requests.remove(index);
        } else {
            requests.push(ClientMessage::Resource {
                request: ResourceRequest::ReleaseResults { request_id },
            });
        }
    }
}

impl Pages {
    pub(crate) fn resolve_results(&self, locations: ResultLocations) -> ResultRequest {
        let request_id = allocate_id(&self.transport.subscription);
        self.transport
            .requests
            .borrow_mut()
            .push(ClientMessage::Resource {
                request: ResourceRequest::ResolveResults {
                    request_id,
                    locations,
                },
            });
        ResultRequest {
            id: request_id,
            transport: self.transport.clone(),
        }
    }
}
