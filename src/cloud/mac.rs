//! One ephemeral URLSession per exchange. No disk storage, redirects,
//! credential store or cross-provider cookies. The system validates TLS.
use super::*;
use block2::DynBlock;
use objc2::{
    AllocAnyThread, DefinedClass, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_foundation::{
    NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSObject, NSObjectProtocol, NSString,
    NSURL, NSURLRequest, NSURLRequestCachePolicy, NSURLResponse, NSURLSession,
    NSURLSessionConfiguration, NSURLSessionDataDelegate, NSURLSessionDataTask,
    NSURLSessionDelegate, NSURLSessionResponseDisposition as Disposition, NSURLSessionTask,
    NSURLSessionTaskDelegate,
};

define_class!(
    // SAFETY: NSObject has no subclass requirements. Only a thread-safe
    // sender and atomics are shared with the private serial delegate queue.
    #[unsafe(super=NSObject)]
    #[name = "BurnOSProviderDelegate"]
    #[ivars=Sink]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}
    unsafe impl NSURLSessionDelegate for Delegate {}
    unsafe impl NSURLSessionTaskDelegate for Delegate {
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        fn redirect(
            &self,
            _: &NSURLSession,
            _: &NSURLSessionTask,
            response: &NSHTTPURLResponse,
            _: &NSURLRequest,
            callback: &DynBlock<dyn Fn(*mut NSURLRequest)>,
        ) {
            self.ivars().status(response.statusCode() as u32);
            callback.call((std::ptr::null_mut(),))
        }

        #[unsafe(method(URLSession:task:didCompleteWithError:))]
        fn completed(&self, _: &NSURLSession, _: &NSURLSessionTask, error: Option<&NSError>) {
            if error.is_some() {
                self.ivars().fail(UNAVAILABLE)
            } else {
                self.ivars().finish()
            }
        }
    }
    unsafe impl NSURLSessionDataDelegate for Delegate {
        #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
        fn response(
            &self,
            _: &NSURLSession,
            _: &NSURLSessionDataTask,
            response: &NSURLResponse,
            callback: &DynBlock<dyn Fn(Disposition)>,
        ) {
            let code = response
                .downcast_ref::<NSHTTPURLResponse>()
                .map(|r| r.statusCode() as u32)
                .unwrap_or(0);
            let allowed = self.ivars().status(code)
                && (!self.ivars().page
                    || self.ivars().accepts_type(
                        &response
                            .MIMEType()
                            .map(|s| s.to_string())
                            .unwrap_or_default(),
                    ));
            callback.call((if allowed {
                Disposition::Allow
            } else {
                Disposition::Cancel
            },))
        }
        #[unsafe(method(URLSession:dataTask:didReceiveData:))]
        fn data(&self, _: &NSURLSession, task: &NSURLSessionDataTask, data: &NSData) {
            // SAFETY: URLSession supplies immutable data for the duration
            // of this callback. The sink bounds and copies accepted bytes.
            if !self.ivars().chunk(unsafe { data.as_bytes_unchecked() }) {
                task.cancel()
            }
        }
    }
);

pub(super) struct Session(Retained<NSURLSession>);
impl Drop for Session {
    fn drop(&mut self) {
        autoreleasepool(|_| self.0.invalidateAndCancel());
    }
}

impl Session {
    pub(super) fn start(target: Address, exchange: Exchange, sink: Sink) -> Result<Self> {
        autoreleasepool(|_| {
            let scheme = if target.secure { "https" } else { "http" };
            let url = NSURL::URLWithString(&NSString::from_str(&format!(
                "{scheme}://{}:{}{}",
                target.host, target.port, target.path
            )))
            .ok_or("Provider address unavailable.")?;
            let request = NSMutableURLRequest::requestWithURL(&url);
            request.setHTTPShouldHandleCookies(false);
            request.setCachePolicy(NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData);
            let set = |name: &str, value: &str| {
                request.setValue_forHTTPHeaderField(
                    Some(&NSString::from_str(value)),
                    &NSString::from_str(name),
                )
            };
            set("Cache-Control", "no-store");
            if let Exchange::Provider { key, body } = exchange {
                let header = Secret(format!("Bearer {}", key.as_str()).into_bytes());
                set("Authorization", header.as_str());
                if let Some(body) = body {
                    set("Content-Type", "application/json");
                    set("Accept", "text/event-stream");
                    request.setHTTPMethod(&NSString::from_str("POST"));
                    request.setHTTPBody(Some(&NSData::with_bytes(&body)));
                } else {
                    set("Accept", "application/json")
                }
            } else {
                set("Accept", "text/html, application/xhtml+xml");
                set("User-Agent", "BurnOS/2");
            }
            let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
            config.setHTTPShouldSetCookies(false);
            config.setHTTPCookieStorage(None);
            config.setURLCredentialStorage(None);
            config.setURLCache(None);
            config.setTimeoutIntervalForRequest(20.);
            config.setTimeoutIntervalForResource(60.);
            let allocated = Delegate::alloc().set_ivars(sink);
            // SAFETY: NSObject's designated initializer for our allocated
            // subclass. A nil queue asks the system for a serial queue.
            let session = unsafe {
                let delegate: Retained<Delegate> = msg_send![super(allocated), init];
                NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
                    &config,
                    Some(ProtocolObject::from_ref(&*delegate)),
                    None,
                )
            };
            let task = session.dataTaskWithRequest(&request);
            task.resume();
            Ok(Self(session))
        })
    }
}
