(() => {
    const input = document.getElementById('url');
    if (!input) return;

    function validate() {
        input.setCustomValidity('');
        if (!input.value || input.validity.typeMismatch) return;
        const url = new URL(input.value);
        if (['start.gg', 'www.start.gg'].includes(url.hostname) && !/\/event\/[^/]/.test(url.pathname)) {
            input.setCustomValidity('Enter a start.gg event URL that includes /event/ followed by the event slug.');
        }
    }

    input.addEventListener('input', validate);
    validate();
})();
