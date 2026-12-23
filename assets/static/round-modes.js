document.addEventListener('DOMContentLoaded', () => {
    const editor = document.getElementById('round-modes');
    if (!editor) return;
    const field = editor.closest('fieldset') || editor;
    const generator = document.getElementById('seed_gen_type');
    const rows = document.getElementById('round-mode-rows');
    const add = document.getElementById('add-round-mode');

    function updateVisibility() {
        field.hidden = !['alttpr_dr', 'alttpr_dr_latest'].includes(generator.value)
            && !Array.from(rows.querySelectorAll('input')).some(input => input.value.trim());
    }
    generator.addEventListener('change', updateVisibility);
    updateVisibility();

    editor.querySelectorAll('button').forEach(button => {
        button.classList.add('button');
        button.hidden = false;
    });
    function clearRow(row) {
        row.querySelectorAll('input').forEach(input => input.value = input.defaultValue = '');
        row.querySelector('input').focus();
    }
    add.addEventListener('click', () => {
        const row = rows.firstElementChild.cloneNode(true);
        rows.append(row);
        clearRow(row);
    });
    rows.addEventListener('click', event => {
        const button = event.target.closest('button');
        if (!button) return;
        const row = button.parentElement;
        if (rows.childElementCount === 1) {
            clearRow(row);
        } else {
            const next = row.nextElementSibling || row.previousElementSibling;
            row.remove();
            next.querySelector('input').focus();
        }
    });
});
