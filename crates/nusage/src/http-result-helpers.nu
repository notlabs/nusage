# Execute an HTTP request and return the response without raising on non-2xx
# status codes, so wrappers with declared `nusage-error` variants can classify declared errors
# into `Err` and raise `Defect` for undeclared statuses.
def "nus request-raw" [request: record]: nothing -> record<status: int, body: any, url: string, method: string, message: string> {
    nus http-send $request
}
